//! The messages between the recovery and one plug-in's own process.
//!
//! One JSON object per line travels over the child's stdin and stdout. The
//! child owns no display or input device: it asks for drawing, input and
//! network through these messages, and the recovery keeps every decision
//! about what the plug-in may reach.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, BufRead, Write};

/// The recovery tells the child to render one frame or pass on an event,
/// and answers the requests the child made while rendering.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ToChild {
    /// Draw one frame at this size. `id` comes back in [`FromChild::FrameDone`].
    Frame { id: u32, w: u32, h: u32 },
    /// A finger inside the plug-in's rectangle.
    Touch { kind: u8, x: f32, y: f32 },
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
    TouchRes { consumed: bool },
    KeyRes { consumed: bool },
    /// A permission the manifest named that this build does not know.
    Warning { text: String },
}

/// Write one newline-terminated message.
pub fn write<W: Write, M: Serialize>(out: &mut W, msg: &M) -> io::Result<()> {
    let line = serde_json::to_vec(msg).map_err(io::Error::other)?;
    out.write_all(&line)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// Read one message. `None` means the other side closed the channel.
pub fn read<R: BufRead, M: DeserializeOwned>(input: &mut R) -> io::Result<Option<M>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let msg = serde_json::from_str(line.trim_end()).map_err(io::Error::other)?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_one_line_round_trips() {
        let frames = [
            ToChild::Frame { id: 7, w: 300, h: 400 },
            ToChild::Touch { kind: 1, x: 1.5, y: -2.0 },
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
        ];
        for request in requests {
            let mut line = Vec::new();
            write(&mut line, &request).unwrap();
            let back: FromChild = read(&mut &line[..]).unwrap().unwrap();
            assert_eq!(format!("{request:?}"), format!("{back:?}"));
        }
    }
}
