//! The RouterOS API word codec.
//!
//! A word is a length followed by that many bytes. The length takes one to five bytes:
//!
//! | length            | bytes | first byte  |
//! |-------------------|-------|-------------|
//! | < 0x80            | 1     | `0xxxxxxx`  |
//! | < 0x4000          | 2     | `10xxxxxx`  |
//! | < 0x20_0000       | 3     | `110xxxxx`  |
//! | < 0x1000_0000     | 4     | `1110xxxx`  |
//! | up to u32::MAX    | 5     | `11110000`  |
//!
//! A first byte of `0xF8` or above is a control byte, which no reply should carry. A sentence is
//! a run of words closed by an empty word. Replies start with `!re`, `!done`, `!trap`, `!fatal`
//! (or `!empty` on newer routers); attributes are `=name=value`, the tag is `.tag=value`.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The longest word read before the connection is given up (protects memory).
pub const MAX_WORD_LEN: usize = 16 << 20;
/// The most words one sentence may have.
pub const MAX_SENTENCE_WORDS: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// The input ended inside a length.
    Truncated,
    /// A control byte (0xF8 and above) where a length should be.
    ControlByte(u8),
    /// A word longer than [`MAX_WORD_LEN`] or than the encoding allows.
    TooLong(usize),
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CodecError::Truncated => f.write_str("the reply ended inside a word length"),
            CodecError::ControlByte(b) => write!(f, "unexpected control byte 0x{b:02X} in the reply"),
            CodecError::TooLong(n) => write!(f, "a word of {n} bytes is too long"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Encode a word length.
pub fn encode_length(len: usize) -> Result<Vec<u8>, CodecError> {
    let l = len as u64;
    Ok(if l < 0x80 {
        vec![l as u8]
    } else if l < 0x4000 {
        let v = l | 0x8000;
        vec![(v >> 8) as u8, v as u8]
    } else if l < 0x20_0000 {
        let v = l | 0xC0_0000;
        vec![(v >> 16) as u8, (v >> 8) as u8, v as u8]
    } else if l < 0x1000_0000 {
        let v = l | 0xE000_0000;
        vec![(v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8]
    } else if l <= u32::MAX as u64 {
        vec![0xF0, (l >> 24) as u8, (l >> 16) as u8, (l >> 8) as u8, l as u8]
    } else {
        return Err(CodecError::TooLong(len));
    })
}

/// How many bytes follow a length's first byte.
fn extra_bytes(first: u8) -> Result<usize, CodecError> {
    match first {
        b if b & 0x80 == 0 => Ok(0),
        b if b & 0xC0 == 0x80 => Ok(1),
        b if b & 0xE0 == 0xC0 => Ok(2),
        b if b & 0xF0 == 0xE0 => Ok(3),
        0xF0 => Ok(4),
        b => Err(CodecError::ControlByte(b)),
    }
}

/// Decode a length at the start of `bytes`: `(length, bytes used)`.
pub fn decode_length(bytes: &[u8]) -> Result<(usize, usize), CodecError> {
    let first = *bytes.first().ok_or(CodecError::Truncated)?;
    let extra = extra_bytes(first)?;
    if bytes.len() < 1 + extra {
        return Err(CodecError::Truncated);
    }
    let mut value: u64 = match extra {
        0 => first as u64,
        1 => (first & 0x3F) as u64,
        2 => (first & 0x1F) as u64,
        3 => (first & 0x0F) as u64,
        _ => 0,
    };
    for b in &bytes[1..=extra] {
        value = (value << 8) | *b as u64;
    }
    Ok((value as usize, 1 + extra))
}

/// Encode one sentence: each word with its length, then the empty word.
pub fn encode_sentence<S: AsRef<[u8]>>(words: &[S]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    for word in words {
        let word = word.as_ref();
        out.extend(encode_length(word.len())?);
        out.extend_from_slice(word);
    }
    out.push(0);
    Ok(out)
}

/// Decode every complete sentence in `bytes` (tests and the fake router).
pub fn decode_sentences(mut bytes: &[u8]) -> Result<Vec<Vec<Vec<u8>>>, CodecError> {
    let mut sentences = Vec::new();
    let mut current: Vec<Vec<u8>> = Vec::new();
    while !bytes.is_empty() {
        let (len, used) = decode_length(bytes)?;
        bytes = &bytes[used..];
        if len == 0 {
            sentences.push(std::mem::take(&mut current));
            continue;
        }
        if bytes.len() < len {
            return Err(CodecError::Truncated);
        }
        current.push(bytes[..len].to_vec());
        bytes = &bytes[len..];
    }
    Ok(sentences)
}

fn io_error(e: CodecError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e)
}

/// Read one word length from a stream.
pub async fn read_length<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<usize> {
    let mut buf = [0u8; 5];
    reader.read_exact(&mut buf[..1]).await?;
    let extra = extra_bytes(buf[0]).map_err(io_error)?;
    if extra > 0 {
        reader.read_exact(&mut buf[1..=extra]).await?;
    }
    decode_length(&buf[..=extra]).map(|(len, _)| len).map_err(io_error)
}

/// Read one sentence (without the closing empty word).
pub async fn read_sentence<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Vec<Vec<u8>>> {
    let mut words = Vec::new();
    loop {
        let len = read_length(reader).await?;
        if len == 0 {
            return Ok(words);
        }
        if len > MAX_WORD_LEN {
            return Err(io_error(CodecError::TooLong(len)));
        }
        if words.len() >= MAX_SENTENCE_WORDS {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "a reply has too many words"));
        }
        let mut word = vec![0u8; len];
        reader.read_exact(&mut word).await?;
        words.push(word);
    }
}

/// Write one sentence and flush it.
pub async fn write_sentence<W: AsyncWrite + Unpin, S: AsRef<[u8]>>(
    writer: &mut W,
    words: &[S],
) -> std::io::Result<()> {
    let bytes = encode_sentence(words).map_err(io_error)?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// What kind of reply a sentence is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyKind {
    Re,
    Done,
    Trap,
    Fatal,
    Empty,
    Other(String),
}

/// One parsed reply sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub kind: ReplyKind,
    /// `=name=value` words, in order.
    pub attrs: Vec<(String, String)>,
    pub tag: Option<String>,
    /// Other words (a `!fatal` reason).
    pub extra: Vec<String>,
}

impl Reply {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// Router text is mostly ASCII; anything else is read leniently.
fn text(word: &[u8]) -> String {
    String::from_utf8_lossy(word).into_owned()
}

/// Read a reply sentence's words.
pub fn parse_reply(words: &[Vec<u8>]) -> Reply {
    let mut iter = words.iter();
    let kind = match iter.next().map(|w| text(w)) {
        Some(w) if w == "!re" => ReplyKind::Re,
        Some(w) if w == "!done" => ReplyKind::Done,
        Some(w) if w == "!trap" => ReplyKind::Trap,
        Some(w) if w == "!fatal" => ReplyKind::Fatal,
        Some(w) if w == "!empty" => ReplyKind::Empty,
        Some(w) => ReplyKind::Other(w),
        None => ReplyKind::Other(String::new()),
    };
    let mut reply = Reply { kind, attrs: Vec::new(), tag: None, extra: Vec::new() };
    for word in iter {
        let word = text(word);
        if let Some(rest) = word.strip_prefix('=') {
            let (k, v) = rest.split_once('=').unwrap_or((rest, ""));
            reply.attrs.push((k.to_string(), v.to_string()));
        } else if let Some(tag) = word.strip_prefix(".tag=") {
            reply.tag = Some(tag.to_string());
        } else {
            reply.extra.push(word);
        }
    }
    reply
}
