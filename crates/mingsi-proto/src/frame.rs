//! `Content-Length` 帧编解码。
//!
//! 协议要求（协议文档 §3）：一条消息一帧，`Content-Length: N\r\n\r\n<N 字节的 UTF-8 JSON>`；
//! 长度按**字节**而非字符计；一次读取可能拿到半帧或多帧，必须缓冲；单帧上限 16 MiB；
//! 头名大小写不敏感。

use std::io::{BufRead, BufReader, BufWriter, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("流已结束，剩余 {0} 字节未成帧")]
    UnexpectedEof(usize),
    #[error("帧头畸形：{0}")]
    MalformedHeader(String),
    #[error("缺少 Content-Length 头")]
    MissingContentLength,
    #[error("帧长度 {length} 超过上限 {MAX_FRAME_BYTES}")]
    TooLarge { length: usize },
    #[error("帧体不是合法 UTF-8 JSON: {0}")]
    InvalidPayload(String),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// 把带长度的头行解析为正文字节数。只认 Content-Length，其余头忽略（与宿主现状一致）。
fn parse_headers(lines: &[String]) -> Result<usize, FrameError> {
    let mut length = None;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| FrameError::MalformedHeader(line.clone()))?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| FrameError::MalformedHeader(line.clone()))?;
            if parsed > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge { length: parsed });
            }
            length = Some(parsed);
        }
    }
    length.ok_or(FrameError::MissingContentLength)
}

pub struct FrameReader<R: Read> {
    inner: BufReader<R>,
    header_buf: Vec<u8>,
}

impl<R: Read> FrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            inner: BufReader::new(reader),
            header_buf: Vec::with_capacity(64),
        }
    }

    /// 读取下一帧的原始 JSON 文本。阻塞直到凑齐一整帧。
    pub fn read_raw(&mut self) -> Result<String, FrameError> {
        self.header_buf.clear();
        let mut lines: Vec<String> = Vec::new();

        // 逐行读到空行为止。BufReader 内部缓冲天然处理「一次 read 含多帧」的情形。
        loop {
            let mut line = Vec::new();
            let n = self.inner.read_until(b'\n', &mut line)?;
            if n == 0 {
                return Err(if line.is_empty() {
                    FrameError::UnexpectedEof(0)
                } else {
                    FrameError::UnexpectedEof(line.len())
                });
            }
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            if line.is_empty() {
                break;
            }
            lines.push(String::from_utf8_lossy(&line).into_owned());
        }

        let length = parse_headers(&lines)?;
        if length > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge { length });
        }

        self.header_buf.reserve(length);
        // read_exact 会跨多次底层读取补齐，因此半帧也被正确处理。
        let mut body = vec![0u8; length];
        self.inner
            .read_exact(&mut body)
            .map_err(|e| match e.kind() {
                // 声明了长度却读不满，是残缺正文而非普通 I/O 故障，按连接损坏处理。
                std::io::ErrorKind::UnexpectedEof => FrameError::UnexpectedEof(length),
                _ => FrameError::Io(e),
            })?;
        String::from_utf8(body).map_err(|e| FrameError::InvalidPayload(format!("非 UTF-8: {e}")))
    }

    pub fn read_json<T: DeserializeOwned>(&mut self) -> Result<T, FrameError> {
        let raw = self.read_raw()?;
        serde_json::from_str(&raw).map_err(|e| FrameError::InvalidPayload(e.to_string()))
    }

    pub fn into_inner(self) -> BufReader<R> {
        self.inner
    }
}

pub struct FrameWriter<W: Write> {
    inner: BufWriter<W>,
}

impl<W: Write> FrameWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: BufWriter::new(writer),
        }
    }

    /// 写入一帧并立即刷新——协议文档 §10 明确要求不得依赖缓冲。
    pub fn write_raw(&mut self, body: &str) -> Result<(), FrameError> {
        let bytes = body.as_bytes();
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge {
                length: bytes.len(),
            });
        }
        write!(self.inner, "Content-Length: {}\r\n\r\n", bytes.len())?;
        self.inner.write_all(bytes)?;
        self.inner.flush()?;
        Ok(())
    }

    pub fn write_json<T: Serialize>(&mut self, value: &T) -> Result<(), FrameError> {
        let body =
            serde_json::to_string(value).map_err(|e| FrameError::InvalidPayload(e.to_string()))?;
        self.write_raw(&body)
    }

    pub fn flush(&mut self) -> Result<(), FrameError> {
        self.inner.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(body: &str) -> Vec<u8> {
        let mut v = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        v.extend_from_slice(body.as_bytes());
        v
    }

    #[test]
    fn roundtrip_is_byte_accurate_for_cjk() {
        let body = r#"{"title":"晚风心里吹"}"#;
        let mut w = FrameWriter::new(Vec::new());
        w.write_raw(body).unwrap();
        let bytes = w.inner.into_inner().unwrap();
        assert_eq!(bytes, framed(body));
        // 中文字符 3 字节，长度必须按字节算
        assert!(body.len() > body.chars().count());
        let mut r = FrameReader::new(&bytes[..]);
        assert_eq!(r.read_raw().unwrap(), body);
    }

    #[test]
    fn splits_multiple_frames_from_one_read() {
        let mut data = framed(r#"{"a":1}"#);
        data.extend(framed(r#"{"b":2}"#));
        let mut r = FrameReader::new(&data[..]);
        assert_eq!(r.read_raw().unwrap(), r#"{"a":1}"#);
        assert_eq!(r.read_raw().unwrap(), r#"{"b":2}"#);
    }

    #[test]
    fn header_name_is_case_insensitive() {
        let raw = b"CONTENT-LENGTH: 7\r\n\r\n{\"x\":1}";
        let mut r = FrameReader::new(&raw[..]);
        assert_eq!(r.read_raw().unwrap(), "{\"x\":1}");
    }

    #[test]
    fn rejects_oversize_frame() {
        let raw = format!("Content-Length: {}\r\n\r\n", MAX_FRAME_BYTES + 1);
        let mut r = FrameReader::new(raw.as_bytes());
        assert!(matches!(
            r.read_raw(),
            Err(FrameError::TooLarge { length }) if length == MAX_FRAME_BYTES + 1
        ));
    }

    #[test]
    fn truncated_body_is_error_not_hang() {
        let raw = framed("{\"a\":1234567890}");
        let truncated = &raw[..raw.len() - 5];
        let mut r = FrameReader::new(truncated);
        assert!(matches!(r.read_raw(), Err(FrameError::UnexpectedEof(_))));
    }

    #[test]
    fn missing_content_length_is_error() {
        let raw = b"X-Other: 1\r\n\r\n{}";
        let mut r = FrameReader::new(&raw[..]);
        assert!(matches!(
            r.read_raw(),
            Err(FrameError::MissingContentLength)
        ));
    }
}
