use vulpine_pyjson::{provider, pyjson, unicode, unicode314};

fn load(s: &str) -> Result<pyjson::Value, String> {
    pyjson::loads(&pyjson::str_of(s))
}

fn compact(v: &pyjson::Value) -> String {
    let mut out = String::new();
    pyjson::dump_compact(&mut out, v);
    out
}

#[test]
fn errors_carry_the_c_scanner_positions() {
    let cases = [
        ("", "Expecting value: line 1 column 1 (char 0)"),
        (
            "{",
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
        ),
        (
            "{\"a\":1,}",
            "Expecting property name enclosed in double quotes: line 1 column 8 (char 7)",
        ),
        ("[1 2]", "Expecting ',' delimiter: line 1 column 4 (char 3)"),
        (
            "\"a\\u12\"",
            "Invalid \\uXXXX escape: line 1 column 4 (char 3)",
        ),
        (
            "\"\\ud800\\uzzzz\"",
            "Invalid \\uXXXX escape: line 1 column 9 (char 8)",
        ),
        (
            "\"a\u{1}\"",
            "Invalid control character at: line 1 column 3 (char 2)",
        ),
        ("01", "Extra data: line 1 column 2 (char 1)"),
        ("[1,\n 2,\n x]", "Expecting value: line 3 column 2 (char 9)"),
        (
            "\"\\ud800\\",
            "Unterminated string starting at: line 1 column 1 (char 0)",
        ),
        (
            "\u{feff}{}",
            "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)",
        ),
        (
            "  {\"a\": [1, {\"b\": }]}",
            "Expecting value: line 1 column 19 (char 18)",
        ),
    ];
    for (input, want) in cases {
        assert_eq!(load(input).unwrap_err(), want, "{input:?}");
    }
    assert_eq!(compact(&load("\"\\u12345\"").unwrap()), "\"\\u12345\"");
}

#[test]
fn utf8_errors_match_cpython() {
    let cases: [(&[u8], &str); 5] = [
        (
            b"\xff",
            "'utf-8' codec can't decode byte 0xff in position 0: invalid start byte",
        ),
        (
            b"\xe2\x82",
            "'utf-8' codec can't decode bytes in position 0-1: unexpected end of data",
        ),
        (
            b"\xed\xa0\x80x",
            "'utf-8' codec can't decode byte 0xed in position 0: invalid continuation byte",
        ),
        (
            b"\xe2\x82x\x82",
            "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte",
        ),
        (
            b"a\xc3",
            "'utf-8' codec can't decode byte 0xc3 in position 1: unexpected end of data",
        ),
    ];
    for (input, want) in cases {
        assert_eq!(pyjson::decode_utf8(input).unwrap_err(), want);
    }
    assert_eq!(
        pyjson::decode_utf8("é\u{1f98a}".as_bytes()).unwrap(),
        vec![0xE9, 0x1F98A]
    );
}

#[test]
fn indent_one_matches_python() {
    let v = load("{\"a\": [], \"b\": {}, \"c\": [1, {\"d\": null}]}").unwrap();
    let mut out = String::new();
    pyjson::dump_indent(&mut out, &v, 0);
    assert_eq!(
        out,
        "{\n \"a\": [],\n \"b\": {},\n \"c\": [\n  1,\n  {\n   \"d\": null\n  }\n ]\n}"
    );
    assert_eq!(compact(&v), "{\"a\":[],\"b\":{},\"c\":[1,{\"d\":null}]}");
}

#[test]
fn int_takes_unicode_digits() {
    assert_eq!(
        pyjson::py_int(&pyjson::str_of("\u{663}2")).as_deref(),
        Some("32")
    );
    assert_eq!(pyjson::py_int(&pyjson::str_of("\u{b2}")), None);
    assert_eq!(
        pyjson::py_int(&pyjson::str_of(" -0_1 ")).as_deref(),
        Some("-1")
    );
}

#[test]
fn float_repr_and_provider_helpers() {
    for (x, want) in [
        (1e16, "1e+16"),
        (1e15, "1000000000000000.0"),
        (1e-7, "1e-07"),
        (0.0001, "0.0001"),
        (-0.0, "-0.0"),
    ] {
        assert_eq!(pyjson::float_repr(x), want);
    }
    assert!(provider::loads("1".repeat(4301).as_bytes()).is_none());
    assert_eq!(provider::py_float(" 1_0.5 "), Some(10.5));
    assert_eq!(provider::py_int("0503").as_deref(), Some("503"));
    assert!(unicode::DECIMAL.len() < unicode314::DECIMAL.len());
}
