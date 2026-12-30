use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD_INDIFFERENT},
};

pub fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// File arguments may omit padding or wrap lines.
pub fn decode(text: &str) -> Result<Vec<u8>, String> {
    let limit = super::MAX_FILE.div_ceil(3) * 4;
    let compact: Vec<u8> = (text.bytes())
        .filter(|c| !c.is_ascii_whitespace())
        .take(limit + 1)
        .collect();
    if compact.len() > limit {
        return Err("the file is larger than 16 MiB".into());
    }
    STANDARD_NO_PAD_INDIFFERENT
        .decode(compact)
        .map_err(|_| "not base64".into())
}

#[test]
fn file_padding() {
    for text in ["YQ==", "YQ", " Y\nQ==\t"] {
        assert_eq!(decode(text).unwrap(), b"a");
    }
    for text in ["A", "Y=Q=", "YQ===", "YR==", "YQ==YQ=="] {
        assert!(decode(text).is_err(), "{text}");
    }
}
