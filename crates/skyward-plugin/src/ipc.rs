//! The messages between the recovery and one plug-in's own process.
//!
//! Small messages are one UTF-8 JSON object per line. Decoded RGBA bitmaps
//! use a length-prefixed binary frame on the same channel so pixels are not
//! expanded into a JSON number array. The child owns no display or input
//! device: it asks for drawing, input, files and network through these
//! messages, and the recovery keeps every decision about what it may reach.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, BufRead, ErrorKind, Write};

const BINARY_MAGIC: u8 = 0;
/// A binary frame's JSON header, enough to name the message and its size.
const MAX_META_LEN: usize = 16 * 1024;
/// Upper bound for one RGBA payload: 4096 x 4096, or 64 MiB.
pub const MAX_BITMAP_BYTES: usize = 64 * 1024 * 1024;

/// One finger change, in coordinates local to the plug-in's rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TouchPoint {
    /// 0: finger down, 1: moved, 2: lifted.
    pub kind: u8,
    /// The touch panel's slot number for this finger.
    pub finger: u8,
    /// Fingers the plug-in owns at this event; on an `up` the count left.
    pub count: u8,
    pub x: f32,
    pub y: f32,
}

/// The recovery tells the child to render one frame or pass on an event,
/// and answers the requests the child made while rendering.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ToChild {
    /// Draw one frame at this size. `id` comes back in [`FromChild::FrameDone`].
    Frame { id: u32, w: u32, h: u32 },
    /// A finger inside the plug-in's rectangle. Kept for a single event;
    /// a whole report from the touch panel uses [`ToChild::TouchFrame`].
    Touch { kind: u8, finger: u8, count: u8, x: f32, y: f32 },
    /// Every finger change from one report of the touch panel. The child
    /// passes them on in order and answers once.
    TouchFrame { points: Vec<TouchPoint> },
    /// A key code from [`crate::abi`].
    Key { code: u32 },
    /// The width of UTF-8 text at this size.
    TextWidth { req: u32, width: f32 },
    /// The answer to [`FromChild::HttpGetReq`]. `id` is 0 when refused.
    HttpGet { req: u32, id: i32 },
    /// The answer to [`FromChild::HttpPollReq`].
    HttpPoll { req: u32, code: i32, buf: Vec<u8> },
    /// The answer to [`FromChild::FileOpenReq`]. `handle` is negative on error.
    FileOpen { req: u32, handle: i64 },
    /// The answer to [`FromChild::FileReadReq`]. `code` is bytes read, 0 at
    /// EOF, or a negative error.
    FileRead { req: u32, code: i64, buf: Vec<u8> },
    /// The answer to [`FromChild::FileWriteReq`].
    FileWrite { req: u32, n: i64 },
    /// The answer to [`FromChild::FileSeekReq`].
    FileSeek { req: u32, pos: i64 },
    /// The answer to [`FromChild::FileCloseReq`].
    FileClose { req: u32, code: i32 },
    /// The answer to [`FromChild::FileRemoveReq`].
    FileRemove { req: u32, code: i32 },
    /// The answer to [`FromChild::DirOpenReq`]. `handle` is negative on error.
    DirOpen { req: u32, handle: i64 },
    /// The answer to [`FromChild::DirNextReq`]. `status` is 1 for an entry, 0
    /// at the end, or a negative file error.
    DirNext { req: u32, status: i64, kind: u8, name_len: u32, name: Vec<u8>, size: u64, modified: i64 },
    /// The answer to [`FromChild::DirCloseReq`].
    DirClose { req: u32, code: i32 },
    /// The answer to [`FromChild::StatReq`]. `status` is 0 or a negative error.
    Stat { req: u32, status: i32, kind: u8, size: u64, modified: i64 },
    /// The answer to [`FromChild::LocaleReq`]. `text` is the locale key the
    /// plug-in's `localizations` use, e.g. `zh_CN` or `en`.
    Locale { req: u32, text: String },
    /// Leave the plug-in and unload its library.
    Shutdown,
}

/// The child asks the recovery to draw, and reports what it did with input.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum FromChild {
    /// The library is loaded and its instance exists.
    Ready,
    /// The library could not be loaded. The child exits after this.
    Failed { why: String },
    /// One frame was rendered. Commands before this belong to `id`.
    FrameDone { id: u32 },
    FillRect { x: f32, y: f32, w: f32, h: f32, color: u32 },
    FillRoundRect { x: f32, y: f32, w: f32, h: f32, r: f32, color: u32 },
    Text { x: f32, baseline: f32, px: f32, color: u32, text: String },
    TextWidthReq { req: u32, px: f32, text: String },
    HttpGetReq { req: u32, url: String },
    HttpPollReq { req: u32, id: i32, cap: usize },
    FileOpenReq { req: u32, path: Vec<u8>, flags: u32 },
    FileReadReq { req: u32, handle: i64, cap: usize },
    FileWriteReq { req: u32, handle: i64, buf: Vec<u8> },
    FileSeekReq { req: u32, handle: i64, offset: i64, whence: u8 },
    FileCloseReq { req: u32, handle: i64 },
    FileRemoveReq { req: u32, path: Vec<u8> },
    DirOpenReq { req: u32, path: Vec<u8> },
    DirNextReq { req: u32, handle: i64, name_cap: usize },
    DirCloseReq { req: u32, handle: i64 },
    StatReq { req: u32, path: Vec<u8> },
    /// Ask for the locale the user chose, as a `localizations` key.
    LocaleReq { req: u32, cap: usize },
    /// A decoded RGBA8 bitmap. This variant travels in a binary frame; the
    /// `pixels` field is skipped by ordinary JSON serialization.
    BitmapDraw {
        req: u32,
        x: f32,
        y: f32,
        w: u32,
        h: u32,
        src_w: u32,
        src_h: u32,
        #[serde(skip)]
        pixels: Vec<u8>,
    },
    TouchRes { consumed: bool },
    KeyRes { consumed: bool },
    /// A permission the manifest named that this build does not know.
    Warning { text: String },
}

/// Header of a binary bitmap frame. It is written as JSON, then followed by
/// the raw RGBA bytes, so only small metadata passes through `serde_json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum BinaryMeta {
    BitmapDraw { req: u32, x: f32, y: f32, w: u32, h: u32, src_w: u32, src_h: u32, len: u64 },
}

/// Rebuild a message received in a binary frame.
pub trait FromBinary: Sized {
    fn from_binary(meta: &[u8], pixels: Vec<u8>) -> Result<Self, String>;
}

impl FromBinary for FromChild {
    fn from_binary(meta: &[u8], pixels: Vec<u8>) -> Result<Self, String> {
        match serde_json::from_slice::<BinaryMeta>(meta).map_err(|e| e.to_string())? {
            BinaryMeta::BitmapDraw { req, x, y, w, h, src_w, src_h, len } => {
                if len as usize != pixels.len() {
                    return Err("bitmap length does not match its header".into());
                }
                Ok(FromChild::BitmapDraw { req, x, y, w, h, src_w, src_h, pixels })
            }
        }
    }
}

impl FromBinary for ToChild {
    fn from_binary(_meta: &[u8], _pixels: Vec<u8>) -> Result<Self, String> {
        Err("binary frames are only sent from the plug-in process".into())
    }
}

/// Write one newline-terminated JSON message.
pub fn write<W: Write, M: Serialize>(out: &mut W, msg: &M) -> io::Result<()> {
    let line = serde_json::to_vec(msg).map_err(io::Error::other)?;
    out.write_all(&line)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// Write a binary bitmap frame: magic, header length, payload length, header
/// JSON, then raw RGBA bytes. Nothing inside the payload is escaped.
pub fn write_bitmap<W: Write>(out: &mut W, meta: &BinaryMeta, pixels: &[u8]) -> io::Result<()> {
    if pixels.len() > MAX_BITMAP_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidInput, "a bitmap is too large for the plug-in channel"));
    }
    let header = serde_json::to_vec(meta).map_err(io::Error::other)?;
    if header.len() > MAX_META_LEN {
        return Err(io::Error::new(ErrorKind::InvalidInput, "a bitmap header is too large"));
    }
    out.write_all(&[BINARY_MAGIC])?;
    out.write_all(&(header.len() as u32).to_le_bytes())?;
    out.write_all(&(pixels.len() as u64).to_le_bytes())?;
    out.write_all(&header)?;
    out.write_all(pixels)?;
    out.flush()
}

/// Incremental decoder for the channel. The recovery reads its socket
/// without blocking, so a long bitmap frame can arrive over several polls;
/// bytes already taken from the socket stay here until the frame is whole.
#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
    /// How far `pending` has already been searched for a newline.
    scanned: usize,
}

impl Decoder {
    /// Take one complete message from the bytes held so far. `Ok(None)`
    /// means the next frame is still incomplete.
    fn parse<M: DeserializeOwned + FromBinary>(&mut self) -> io::Result<Option<M>> {
        let Some(&first) = self.pending.first() else { return Ok(None) };
        match first {
            b'{' => {
                let Some(at) = self.pending[self.scanned..].iter().position(|b| *b == b'\n') else {
                    self.scanned = self.pending.len();
                    return Ok(None);
                };
                let end = self.scanned + at;
                self.scanned = 0;
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let msg = serde_json::from_slice::<M>(&line[..line.len() - 1]).map_err(io::Error::other)?;
                Ok(Some(msg))
            }
            BINARY_MAGIC => {
                if self.pending.len() < 13 {
                    return Ok(None);
                }
                let header_len = u32::from_le_bytes(self.pending[1..5].try_into().expect("four bytes")) as usize;
                if header_len > MAX_META_LEN {
                    return Err(io::Error::new(ErrorKind::InvalidData, "a bitmap header is too large"));
                }
                let payload_len = usize::try_from(u64::from_le_bytes(
                    self.pending[5..13].try_into().expect("eight bytes"),
                ))
                .map_err(|_| io::Error::new(ErrorKind::InvalidData, "a bitmap is too large"))?;
                if payload_len > MAX_BITMAP_BYTES {
                    return Err(io::Error::new(ErrorKind::InvalidData, "a bitmap is too large"));
                }
                let whole = 13usize.checked_add(header_len).and_then(|n| n.checked_add(payload_len));
                let Some(whole) = whole else {
                    return Err(io::Error::new(ErrorKind::InvalidData, "a bitmap is too large"));
                };
                if self.pending.len() < whole {
                    return Ok(None);
                }
                self.scanned = 0;
                let frame: Vec<u8> = self.pending.drain(..whole).collect();
                let msg = M::from_binary(&frame[13..13 + header_len], frame[13 + header_len..].to_vec())
                    .map_err(io::Error::other)?;
                Ok(Some(msg))
            }
            _ => Err(io::Error::new(ErrorKind::InvalidData, "the plug-in channel has an unknown frame")),
        }
    }

    /// Poll one message. `WouldBlock` means no complete frame has arrived
    /// yet; `Ok(None)` means the channel reached EOF between messages.
    pub fn poll<R: BufRead, M: DeserializeOwned + FromBinary>(&mut self, input: &mut R) -> io::Result<Option<M>> {
        if let Some(msg) = self.parse::<M>()? {
            return Ok(Some(msg));
        }
        loop {
            let taken = {
                let available = input.fill_buf()?;
                if available.is_empty() {
                    if self.pending.is_empty() {
                        return Ok(None);
                    }
                    return Err(io::Error::new(ErrorKind::UnexpectedEof, "the plug-in channel ended inside a message"));
                }
                self.pending.extend_from_slice(available);
                available.len()
            };
            input.consume(taken);
            if let Some(msg) = self.parse::<M>()? {
                return Ok(Some(msg));
            }
        }
    }

    /// Poll one byte at a time. Used by the child, whose channel is read
    /// with a fresh short-lived decoder: bytes after the first message stay
    /// in the caller's `BufRead` rather than in a decoder that is dropped.
    fn poll_one<R: BufRead, M: DeserializeOwned + FromBinary>(&mut self, input: &mut R) -> io::Result<Option<M>> {
        if let Some(msg) = self.parse::<M>()? {
            return Ok(Some(msg));
        }
        loop {
            let byte = {
                let available = input.fill_buf()?;
                if available.is_empty() {
                    if self.pending.is_empty() {
                        return Ok(None);
                    }
                    return Err(io::Error::new(ErrorKind::UnexpectedEof, "the channel ended inside a message"));
                }
                available[0]
            };
            self.pending.push(byte);
            input.consume(1);
            if let Some(msg) = self.parse::<M>()? {
                return Ok(Some(msg));
            }
        }
    }
}

/// Read one message from a channel that can block. `None` means EOF.
pub fn read<R: BufRead, M: DeserializeOwned + FromBinary>(input: &mut R) -> io::Result<Option<M>> {
    Decoder::default().poll_one(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn messages_survive_one_line_round_trips() {
        let frames = [
            ToChild::Frame { id: 7, w: 300, h: 400 },
            ToChild::Touch { kind: 1, finger: 0, count: 1, x: 1.5, y: -2.0 },
            ToChild::TouchFrame {
                points: vec![
                    TouchPoint { kind: 0, finger: 1, count: 2, x: 10.0, y: 20.0 },
                    TouchPoint { kind: 1, finger: 0, count: 2, x: 30.0, y: 40.0 },
                ],
            },
            ToChild::Key { code: 1 },
            ToChild::TextWidth { req: 3, width: 12.0 },
            ToChild::HttpGet { req: 4, id: 0 },
            ToChild::HttpPoll { req: 5, code: -2, buf: b"why".to_vec() },
            ToChild::FileOpen { req: 6, handle: 9 },
            ToChild::FileRead { req: 7, code: 3, buf: b"abc".to_vec() },
            ToChild::FileWrite { req: 8, n: 3 },
            ToChild::FileSeek { req: 9, pos: 12 },
            ToChild::FileClose { req: 10, code: 0 },
            ToChild::FileRemove { req: 11, code: -1 },
            ToChild::DirOpen { req: 12, handle: 4 },
            ToChild::DirNext { req: 13, status: 1, kind: 1, name_len: 5, name: b"a.jpg".to_vec(), size: 9, modified: 42 },
            ToChild::DirClose { req: 14, code: 0 },
            ToChild::Stat { req: 15, status: 0, kind: 2, size: 7, modified: 8 },
            ToChild::Locale { req: 16, text: "zh_TW".into() },
            ToChild::Shutdown,
        ];
        for frame in frames {
            let mut line = Vec::new();
            write(&mut line, &frame).unwrap();
            let back: ToChild = read(&mut &line[..]).unwrap().unwrap();
            assert_eq!(format!("{frame:?}"), format!("{back:?}"));
        }
    }

    #[test]
    fn a_text_with_a_newline_stays_one_message() {
        let msg = FromChild::Text { x: 0.0, baseline: 1.0, px: 2.0, color: 0, text: "a\nb".into() };
        let mut line = Vec::new();
        write(&mut line, &msg).unwrap();
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
        let back: FromChild = read(&mut &line[..]).unwrap().unwrap();
        assert!(matches!(back, FromChild::Text { .. }));
    }

    #[test]
    fn file_requests_survive_one_line_round_trips() {
        let requests = [
            FromChild::FileOpenReq { req: 1, path: b"a/b.txt".to_vec(), flags: 3 },
            FromChild::FileReadReq { req: 2, handle: 7, cap: 64 },
            FromChild::FileWriteReq { req: 3, handle: 7, buf: vec![0, 1, 2] },
            FromChild::FileSeekReq { req: 4, handle: 7, offset: -2, whence: 1 },
            FromChild::FileCloseReq { req: 5, handle: 7 },
            FromChild::FileRemoveReq { req: 6, path: b"old.txt".to_vec() },
            FromChild::DirOpenReq { req: 7, path: b"/sdcard/DCIM".to_vec() },
            FromChild::DirNextReq { req: 8, handle: 4, name_cap: 256 },
            FromChild::DirCloseReq { req: 9, handle: 4 },
            FromChild::StatReq { req: 10, path: b"pic.jpg".to_vec() },
            FromChild::LocaleReq { req: 11, cap: 16 },
        ];
        for request in requests {
            let mut line = Vec::new();
            write(&mut line, &request).unwrap();
            let back: FromChild = read(&mut &line[..]).unwrap().unwrap();
            assert_eq!(format!("{request:?}"), format!("{back:?}"));
        }
    }

    #[test]
    fn bitmap_pixels_travel_as_binary_not_a_json_array() {
        let pixels: Vec<u8> = (0..64).map(|i| i as u8).collect();
        let meta = BinaryMeta::BitmapDraw { req: 3, x: 1.0, y: 2.0, w: 8, h: 8, src_w: 8, src_h: 8, len: pixels.len() as u64 };
        let mut frame = Vec::new();
        write_bitmap(&mut frame, &meta, &pixels).unwrap();
        assert_eq!(frame[0], BINARY_MAGIC);
        assert!(!frame.windows(4).any(|w| w == b"0,1,"));

        let back: FromChild = read(&mut &frame[..]).unwrap().unwrap();
        match back {
            FromChild::BitmapDraw { req, x, y, w, h, src_w, src_h, pixels: got } => {
                assert_eq!((req, x, y, w, h, src_w, src_h), (3, 1.0, 2.0, 8, 8, 8, 8));
                assert_eq!(got, pixels);
            }
            other => panic!("expected a bitmap frame, got {other:?}"),
        }
    }

    struct Chunked {
        data: Vec<u8>,
        at: usize,
        limit: usize,
    }

    impl Read for Chunked {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = out.len().min(self.limit.saturating_sub(self.at));
            out[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }

    impl BufRead for Chunked {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.at >= self.limit {
                return Err(ErrorKind::WouldBlock.into());
            }
            Ok(&self.data[self.at..self.limit])
        }

        fn consume(&mut self, n: usize) {
            self.at += n;
        }
    }

    #[test]
    fn a_bitmap_frame_can_arrive_in_pieces() {
        let pixels = vec![7u8; 32];
        let meta = BinaryMeta::BitmapDraw { req: 1, x: 0.0, y: 0.0, w: 4, h: 2, src_w: 4, src_h: 2, len: 32 };
        let mut frame = Vec::new();
        write_bitmap(&mut frame, &meta, &pixels).unwrap();

        let mut input = Chunked { data: frame.clone(), at: 0, limit: 10 };
        let mut decoder = Decoder::default();
        let pending = decoder.poll::<_, FromChild>(&mut input).unwrap_err();
        assert_eq!(pending.kind(), ErrorKind::WouldBlock);

        input.limit = 24;
        let pending = decoder.poll::<_, FromChild>(&mut input).unwrap_err();
        assert_eq!(pending.kind(), ErrorKind::WouldBlock);

        input.limit = frame.len();
        let back = decoder.poll::<_, FromChild>(&mut input).unwrap().unwrap();
        assert!(matches!(back, FromChild::BitmapDraw { pixels: got, .. } if got == pixels));
    }

    #[test]
    fn binary_and_json_frames_can_share_one_channel() {
        let mut channel = Vec::new();
        write(&mut channel, &FromChild::Ready).unwrap();
        let pixels = vec![255u8; 16];
        write_bitmap(
            &mut channel,
            &BinaryMeta::BitmapDraw { req: 1, x: 0.0, y: 0.0, w: 2, h: 2, src_w: 2, src_h: 2, len: 16 },
            &pixels,
        )
        .unwrap();
        write(&mut channel, &FromChild::FrameDone { id: 9 }).unwrap();

        let mut input = &channel[..];
        let mut decoder = Decoder::default();
        assert!(matches!(decoder.poll::<_, FromChild>(&mut input).unwrap(), Some(FromChild::Ready)));
        assert!(matches!(decoder.poll::<_, FromChild>(&mut input).unwrap(), Some(FromChild::BitmapDraw { .. })));
        assert!(matches!(decoder.poll::<_, FromChild>(&mut input).unwrap(), Some(FromChild::FrameDone { id: 9 })));
        assert!(decoder.poll::<_, FromChild>(&mut input).unwrap().is_none());
    }
}
