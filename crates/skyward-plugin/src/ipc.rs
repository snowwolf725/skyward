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
}
