use serde_json::json;

use super::*;

#[test]
fn reconstructs_the_inclusive_range_across_crlf_and_long_unicode_lines() {
    let long = format!(
        "{}🦀{}\r\n",
        "a".repeat(DATA_BYTES - 1),
        "é".repeat(DATA_BYTES)
    );
    let crlf_at_cap = format!("{}\r\n", "b".repeat(DATA_BYTES - 1));
    let wanted = format!("first\r\n{long}{crlf_at_cap}last\n");
    let content = format!("skip\n{wanted}also skip\n");
    let mut actual = String::new();
    let mut next = Some(Position { line: 2, byte: 0 });
    let mut pages = 0;
    while let Some(position) = next {
        let arguments = json!({"path": "a", "start_line": position.line, "start_byte": position.byte, "end_line": 5});
        let page = ReadArgs::parse(&arguments).unwrap().page(&content).unwrap();
        assert_eq!(page.span.unwrap().0, position);
        assert!(!page.data.is_empty());
        assert!(page.data.len() <= DATA_BYTES);
        assert!(!page.data.ends_with('\r'));
        actual.push_str(&page.data);
        next = page.next;
        assert!(page.render().len() < 9_000);
        pages += 1;
        assert!(pages <= 10);
    }
    assert!(pages > 3);
    assert_eq!(actual, wanted);
}

#[test]
fn reports_exact_line_and_byte_continuation() {
    let content = format!("short\r\n{}ij\nend", "x".repeat(DATA_BYTES));
    let args = json!({"path": "a"});
    let output = ReadArgs::parse(&args).unwrap().render(&content).unwrap();
    assert_eq!(
        output,
        "short\r\n\n[read_file: line 1 byte 0 to line 1 byte 7 (exclusive); next: start_line=2, start_byte=0]"
    );

    let args = json!({"path": "a", "start_line": 2, "end_line": 2});
    let output = ReadArgs::parse(&args).unwrap().render(&content).unwrap();
    assert!(output.ends_with("\n[read_file: line 2 byte 0 to line 2 byte 8192 (exclusive); next: start_line=2, start_byte=8192]"));

    let args = json!({"path": "a", "start_line": 2, "start_byte": DATA_BYTES, "end_line": 2});
    let output = ReadArgs::parse(&args).unwrap().render(&content).unwrap();
    assert_eq!(
        output,
        "ij\n\n[read_file: line 2 byte 8192 to line 2 byte 8195 (exclusive); end of requested range]"
    );
}

#[test]
fn returns_exact_eof_without_a_spurious_continuation() {
    let args = json!({"path": "a"});
    let args = ReadArgs::parse(&args).unwrap();
    let content = "a".repeat(DATA_BYTES);
    assert_eq!(args.page(&content).unwrap().data, content);
    assert!(args.page(&content).unwrap().next.is_none());
    assert_eq!(
        args.render("").unwrap(),
        "[read_file: no bytes returned; end of requested range]"
    );
}

#[test]
fn rejects_invalid_ranges_offsets_and_numeric_overflow() {
    for options in [
        r#""start_line":0"#,
        r#""start_line":null"#,
        r#""end_line":0"#,
        r#""start_line":3,"end_line":2"#,
        r#""start_byte":-1"#,
        r#""start_line":18446744073709551616"#,
        r#""end_line":18446744073709551616"#,
        r#""start_byte":18446744073709551616"#,
    ] {
        let args = serde_json::from_str(&format!(r#"{{"path":"a",{options}}}"#)).unwrap();
        assert!(ReadArgs::parse(&args).is_err(), "{options}");
    }
    for args in [
        json!({"path": "a", "start_byte": 1}),
        json!({"path": "a", "start_byte": 3}),
        json!({"path": "a", "start_line": 2, "start_byte": 1}),
    ] {
        assert!(ReadArgs::parse(&args).unwrap().render("é").is_err());
    }
}
