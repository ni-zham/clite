//! The word codec: length boundaries, sentences, reply parsing.

use crate::mikrotik::codec::{
    CodecError, ReplyKind, decode_length, decode_sentences, encode_length, encode_sentence, parse_reply,
    read_sentence, write_sentence,
};

#[test]
fn lengths_at_every_boundary() {
    let cases: &[(usize, &[u8])] = &[
        (0, &[0x00]),
        (1, &[0x01]),
        (0x7F, &[0x7F]),
        (0x80, &[0x80, 0x80]),
        (0x3FFF, &[0xBF, 0xFF]),
        (0x4000, &[0xC0, 0x40, 0x00]),
        (0x1F_FFFF, &[0xDF, 0xFF, 0xFF]),
        (0x20_0000, &[0xE0, 0x20, 0x00, 0x00]),
        (0xFFF_FFFF, &[0xEF, 0xFF, 0xFF, 0xFF]),
        (0x1000_0000, &[0xF0, 0x10, 0x00, 0x00, 0x00]),
        (0xFFFF_FFFF, &[0xF0, 0xFF, 0xFF, 0xFF, 0xFF]),
    ];
    for (len, bytes) in cases {
        assert_eq!(encode_length(*len).unwrap(), bytes.to_vec(), "encode {len:#X}");
        assert_eq!(decode_length(bytes).unwrap(), (*len, bytes.len()), "decode {len:#X}");
    }
}

#[test]
fn every_length_round_trips_around_the_boundaries() {
    for edge in [0x80usize, 0x4000, 0x20_0000, 0x1000_0000] {
        for len in edge - 3..edge + 3 {
            let bytes = encode_length(len).unwrap();
            assert_eq!(decode_length(&bytes).unwrap(), (len, bytes.len()), "{len:#X}");
        }
    }
}

#[test]
fn bad_lengths_are_errors() {
    assert_eq!(decode_length(&[]), Err(CodecError::Truncated));
    assert_eq!(decode_length(&[0x80]), Err(CodecError::Truncated));
    assert_eq!(decode_length(&[0xE0, 0x00]), Err(CodecError::Truncated));
    for control in [0xF8u8, 0xFC, 0xFF] {
        assert_eq!(decode_length(&[control, 0, 0, 0, 0]), Err(CodecError::ControlByte(control)));
    }
    if usize::BITS > 32 {
        assert!(matches!(encode_length(1usize << 33), Err(CodecError::TooLong(_))));
    }
}

#[test]
fn sentences_round_trip() {
    let long = "x".repeat(0x4000);
    let words = vec!["/interface/print".to_string(), "?type=ether".into(), long.clone(), ".tag=7".into()];
    let bytes = encode_sentence(&words).unwrap();
    assert_eq!(*bytes.last().unwrap(), 0);
    let mut two = bytes.clone();
    two.extend(encode_sentence(&["!done"]).unwrap());
    let decoded = decode_sentences(&two).unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[0].len(), 4);
    assert_eq!(decoded[0][2].len(), 0x4000);
    assert_eq!(decoded[1], vec![b"!done".to_vec()]);
    assert_eq!(decode_sentences(&bytes[..bytes.len() - 3]), Err(CodecError::Truncated));
}

#[tokio::test]
async fn sentences_cross_a_stream() {
    let (mut a, mut b) = tokio::io::duplex(1 << 20);
    let big = "y".repeat(0x20_0001);
    let words = vec!["!re".to_string(), format!("=data={big}"), "=empty=".into()];
    let sent = words.clone();
    let writer = tokio::spawn(async move { write_sentence(&mut a, &sent).await.unwrap() });
    let read = read_sentence(&mut b).await.unwrap();
    writer.await.unwrap();
    let read: Vec<String> = read.into_iter().map(|w| String::from_utf8(w).unwrap()).collect();
    assert_eq!(read, words);
}

#[tokio::test]
async fn a_control_byte_on_the_wire_is_an_error() {
    let (mut a, mut b) = tokio::io::duplex(64);
    tokio::io::AsyncWriteExt::write_all(&mut a, &[0xF9, 1, 2, 3]).await.unwrap();
    let error = read_sentence(&mut b).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn replies_are_parsed() {
    let words: Vec<Vec<u8>> = ["!re", "=name=ether1", "=comment=a=b=c", "=disabled", ".tag=3"]
        .iter()
        .map(|w| w.as_bytes().to_vec())
        .collect();
    let reply = parse_reply(&words);
    assert_eq!(reply.kind, ReplyKind::Re);
    assert_eq!(reply.tag.as_deref(), Some("3"));
    assert_eq!(reply.attr("name"), Some("ether1"));
    assert_eq!(reply.attr("comment"), Some("a=b=c"));
    assert_eq!(reply.attr("disabled"), Some(""));

    let fatal = parse_reply(&[b"!fatal".to_vec(), b"not logged in".to_vec()]);
    assert_eq!(fatal.kind, ReplyKind::Fatal);
    assert_eq!(fatal.extra, vec!["not logged in".to_string()]);
    assert_eq!(parse_reply(&[b"!trap".to_vec()]).kind, ReplyKind::Trap);
    assert_eq!(parse_reply(&[b"!done".to_vec()]).kind, ReplyKind::Done);
    assert_eq!(parse_reply(&[b"!empty".to_vec()]).kind, ReplyKind::Empty);
}
