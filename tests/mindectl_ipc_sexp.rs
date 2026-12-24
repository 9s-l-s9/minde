// SPDX-License-Identifier: GPL-3.0-or-later

//! Scheme reader/writer and JSON projector of the native mindectl-ipc client:
//! exact-byte unit tests plus a differential run against real Guile.

#[allow(dead_code)]
#[path = "../src/mindectl_ipc/json.rs"]
mod json;
#[allow(dead_code)]
#[path = "../src/mindectl_ipc/sexp.rs"]
mod sexp;

use sexp::{Datum, ReadError, read_one, to_written};
use std::fmt::Write as _;

fn rt(text: &str) -> String {
    to_written(&read_one(text).unwrap_or_else(|e| panic!("{text:?}: {e:?}")))
}

fn code(text: &str) -> Result<Datum, ReadError> {
    read_one(text)
}

#[test]
fn plain_forms_round_trip() {
    for (text, want) in [
        ("(a . (b c))", "(a b c)"),
        ("(a . (b . c))", "(a b . c)"),
        ("(a . ())", "(a)"),
        ("(a b . c)", "(a b . c)"),
        ("()", "()"),
        ("'x", "(quote x)"),
        ("''x", "(quote (quote x))"),
        (
            "`(a ,b ,@c)",
            "(quasiquote (a (unquote b) (unquote-splicing c)))",
        ),
        ("#(1 \"a\" b)", "#(1 \"a\" b)"),
        ("#()", "#()"),
        ("#t", "#t"),
        ("#true", "#t"),
        ("#false", "#f"),
        ("#f", "#f"),
        (" ; c\n (a ; d\n b) ", "(a b)"),
        ("+5", "5"),
        ("-0", "0"),
        ("007", "7"),
        ("-007", "-7"),
        (
            "123456789012345678901234567890",
            "123456789012345678901234567890",
        ),
        ("1.0", "1.0"),
        ("5.", "5.0"),
        (".5", "0.5"),
        ("1e3", "1000.0"),
        ("1E3", "1000.0"),
        ("1e21", "1.0e21"),
        ("1e22", "1.0e22"),
        ("1e-7", "1.0e-7"),
        ("1e-4", "1.0e-4"),
        ("0.001", "0.001"),
        ("1e10", "1.0e10"),
        ("1e7", "1.0e7"),
        ("1000000.0", "1000000.0"),
        ("-0.0", "-0.0"),
        ("123456789012345680000.0", "1.2345678901234568e20"),
        ("12345678901234567000.0", "12345678901234567000.0"),
        ("0.3333333333333333", "0.3333333333333333"),
        ("1.5e-10", "1.5e-10"),
        ("abc", "abc"),
        ("A-b_c?", "A-b_c?"),
        ("->x", "->x"),
        ("...", "..."),
        ("+", "+"),
        ("a.b", "a.b"),
        ("e1", "e1"),
        ("(1 .5)", "(1 0.5)"),
    ] {
        assert_eq!(rt(text), want, "{text:?}");
    }
}

#[test]
fn string_escapes() {
    for (text, want) in [
        (r#""a\nb""#, r#""a\nb""#),
        (r#""\a\b\f\v\r\t\"\\""#, r#""\a\b\f\v\r\t\"\\""#),
        (r#""\0""#, r#""\x00""#),
        // No `;` terminator: the semicolon is a literal character.
        (r#""\x41;""#, r#""A;""#),
        (r#""\x41\u0042\U000043""#, r#""ABC""#),
        (r#""\xFf""#, r#""ÿ""#),
        ("\"a\\\n   b\"", "\"a   b\""),
        ("\"a\nb\tc\rd\"", r#""a\nb\tc\rd""#),
        (
            "\"\u{1}\u{7f}\u{80}\u{a0}\u{ad}\"",
            r#""\x01\x7f\x80\xa0\xad""#,
        ),
        (
            "\"\u{2028}\u{200d}\u{feff}\u{e000}\u{3000}\"",
            r#""\u2028\u200d\ufeff\ue000\u3000""#,
        ),
        ("\"\u{e0001}\u{10fffd}\"", r#""\U0e0001\U10fffd""#),
        ("\"—·…„“😀日本語é'\"", "\"—·…„“😀日本語é'\""),
    ] {
        assert_eq!(rt(text), want, "{text:?}");
    }
}

#[test]
fn exotic_and_invalid() {
    for text in [
        "#\\a",
        "#:k",
        "#u8(1)",
        "#vu8(1)",
        "1/2",
        "#xff",
        "#e1",
        "#i1",
        "+inf.0",
        "-inf.0",
        "+nan.0",
        "#{a}#",
        "#| c |# a",
        "#;a b",
        "#!eof",
        "#'a",
        "#,a",
        "[a]",
        "|a|",
        "0e9999",
        "1e400",
        "1e-400",
        "1d3",
        "1#",
        "a:",
        ":a",
        "#a",
        "1+",
        "1a",
        "+i",
        "-i",
        "+1i",
        "'#:a",
        "{a}",
        "a\\b",
        "a'b",
        "\"\\q\"",
        "\"\\e\"",
        "\"\\x4\"",
        "\"\\ud800\"",
        "\"\\U110000\"",
        "\"a\\\r\nb\"",
        "( . a)",
        "#tx",
        "(a . . b)",
        "(a . .)",
        "#T",
        "\"\u{378}\"",
        "\u{e9}",
        "a\u{a0}b",
        ".a",
        "..",
        ".",
        "a #| c |#",
        "(a #;b)",
        "#2a((1))",
        "5e-324",
        "1e-310",
        "#(a . b)x\u{378}",
    ] {
        let got = code(text);
        assert!(
            matches!(got, Err(ReadError::Exotic) | Err(ReadError::Invalid)),
            "{text:?} -> {got:?}"
        );
    }
    for text in [
        "#\\a",
        "#:k",
        "#u8(1)",
        "1/2",
        "#xff",
        "+inf.0",
        "#{a}#",
        "#| c |# a",
        "#;a b",
        "#!eof",
        "[a]",
        "1e400",
        "#tx",
        "(a . . b)",
        "(a . .)",
        "( . a)",
        "a #| c |#",
        "1d3",
        ".",
        "\"\\q\"",
    ] {
        assert_eq!(code(text), Err(ReadError::Exotic), "{text:?}");
    }
    for text in [
        "",
        "   ",
        " ; c",
        ")",
        "(a",
        "a)",
        "(a . b c)",
        "(a .)",
        "(a . b . c)",
        "\"abc",
        "a b",
        "(a) (b)",
        "'",
        "#(a . b)",
        "(a . b",
        "((a)",
        "1 2",
    ] {
        assert_eq!(code(text), Err(ReadError::Invalid), "{text:?}");
    }
}

#[test]
fn constructors_and_accessors() {
    assert_eq!(sexp::symbol("abc"), Some(Datum::Sym("abc".into())));
    for bad in [
        "", "a b", "1", "+i", "#a", ".a", "a:", "A\u{e9}", "a'b", "a|b", "-inf.0",
    ] {
        assert_eq!(sexp::symbol(bad), None, "{bad:?}");
    }
    assert!(sexp::string("hello — wörld").is_some());
    assert!(sexp::string("\u{378}").is_none());
    let d = read_one("((status . error) (n 1 2) (f . #f) skipped 5 (x))").unwrap();
    assert!(d.assq_ref("status").unwrap().is_sym("error"));
    assert_eq!(to_written(&d.assq_ref("n").unwrap()), "(1 2)");
    assert_eq!(d.assq_ref("f").as_deref(), Some(&Datum::Bool(false)));
    assert_eq!(to_written(&d.assq_ref("x").unwrap()), "()");
    assert_eq!(d.assq_ref("y"), None);
    assert_eq!(Datum::Int("5".into()).assq_ref("a"), None);
    assert_eq!(d.as_list().map(<[Datum]>::len), Some(6));
    assert_eq!(read_one("(a . b)").unwrap().as_list(), None);
    let mut shown = String::new();
    sexp::display(&read_one("(\"a b\" (\"c\") x)").unwrap(), &mut shown);
    assert_eq!(shown, "(a b (c) x)");
    assert_eq!(
        to_written(&Datum::cons(
            Datum::Int("1".into()),
            Datum::List(vec![Datum::Int("2".into())], None)
        )),
        "(1 2)"
    );
}

#[test]
fn deep_and_long() {
    let deep = format!("{}a{}", "(".repeat(5000), ")".repeat(5000));
    assert_eq!(code(&deep), Err(ReadError::Exotic));
    let quotes = format!("{}a", "'".repeat(5000));
    assert_eq!(code(&quotes), Err(ReadError::Exotic));
    let ok = format!("{}a{}", "(".repeat(100), ")".repeat(100));
    assert_eq!(rt(&ok), ok);
    let mut long = String::from("(");
    for index in 0..400_000 {
        write!(long, "{index} ").unwrap();
    }
    long.push(')');
    let datum = read_one(&long).unwrap();
    assert_eq!(datum.as_list().map(<[Datum]>::len), Some(400_000));
    let mut out = String::new();
    sexp::write(&datum, &mut out);
    assert_eq!(out.len(), long.len() - 1);
}

#[test]
fn json_projection() {
    let j = |text: &str, kind: &str| json::control_json(&read_one(text).unwrap(), kind);
    assert_eq!(
        j("((a . 1) (b . null) (c . \"x\\\"y\") (d . sym))", "x").unwrap(),
        r#"{"a":1,"b":null,"c":"x\"y","d":"sym"}"#
    );
    assert_eq!(j("#f", "desktop").unwrap(), "false");
    assert_eq!(j("()", "desktop").unwrap(), "{}");
    assert_eq!(j("\"\"", "raw").unwrap(), "\"\"");
    assert_eq!(j("\"a\\n\\u0001é\"", "raw").unwrap(), "\"a\\n\\u0001é\"");
    assert_eq!(j("(a 1)", "raw").unwrap(), r#"{"$scheme":"(a 1)"}"#);
    assert_eq!(j("1.0e21", "raw").unwrap(), "1.0e21");
    assert_eq!(
        j("((windows ((a . 1)) ((b . 2))) (n . #t))", "windows").unwrap(),
        r#"{"windows":[{"a":1},{"b":2}],"n":true}"#
    );
    assert_eq!(
        j("(error k (1 2) \"m\" \"\" ((stage . x)))", "ipc-error").unwrap(),
        r#"{"error":{"code":"k","arguments":{"$scheme":"(1 2)"},"message":"m","metadata":{"stage":"x"}}}"#
    );
    assert_eq!(
        j("(error k () \"m\")", "ipc-error").unwrap(),
        r#"{"error":{"code":"k","arguments":{"$scheme":"()"},"message":"m","metadata":{}}}"#
    );
    assert!(j("(error k)", "ipc-error").is_err());
    assert!(j("5", "desktop").is_err());
    assert!(j("(5)", "desktop").is_err());
    assert!(j("((\"a\" . 1))", "desktop").is_err());
    assert!(j("((windows . 5))", "windows").is_err());
    assert!(j("((windows . #(1)))", "windows").is_err());
    assert_eq!(
        j("((windows . #(((a . 1)))))", "windows").unwrap(),
        r#"{"windows":[{"a":1}]}"#
    );
    assert_eq!(
        j(
            "((status . applied) (value . ((screenshot . \"/tmp/a.png\") (new-windows . #(1 2)) (settled . quiet))))",
            "action"
        )
        .unwrap(),
        r#"{"status":"applied","value":{"$scheme":"((screenshot . \"/tmp/a.png\") (new-windows . #(1 2)) (settled . quiet))","screenshot":"/tmp/a.png","new-windows":[1,2],"settled":"quiet"}}"#
    );
    assert_eq!(
        j(
            "((status . error) (error . ((code . invalid-step) (details . ((step . 1) (reason . \"bad\"))))))",
            "action"
        )
        .unwrap(),
        r#"{"status":"error","error":{"code":"invalid-step","details":{"$scheme":"((step . 1) (reason . \"bad\"))","step":1,"reason":"bad"}}}"#
    );
    // Duplicate keys or reserved $scheme key fall back cleanly to raw $scheme.
    assert_eq!(
        j("((status . applied) (value . (($scheme . 1))))", "action").unwrap(),
        r#"{"status":"applied","value":{"$scheme":"(($scheme . 1))"}}"#
    );
    assert_eq!(
        j("((status . applied) (value . ((a . 1) (a . 2))))", "action").unwrap(),
        r#"{"status":"applied","value":{"$scheme":"((a . 1) (a . 2))"}}"#
    );
}

// ------------------------------------------------------- differential

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const NASTY: &[&str] = &[
    "",
    "a",
    "Hello World",
    "a\"b\\c",
    "line\nbreak",
    "tab\there",
    "\u{1}",
    "\u{7f}",
    "—",
    "·",
    "…",
    "„Zitat“",
    "😀",
    "\u{200d}",
    "\u{a0}",
    "\u{2028}",
    "\u{e000}",
    "\u{feff}",
    "é",
    "日本語",
    "\0",
    "a\\",
    "\"",
    "\\",
    "\r\n",
    "\u{10ffff}",
    "\u{1f600}\u{200d}\u{1f525}",
    "ÿĀ",
    "\u{85}",
    "\u{ad}",
    "\u{3000}",
    "emoji 🎉 title — Firefox",
    "\u{378}",
    "\u{ffff}",
    "x\u{300}",
    "\u{1b}[0m",
    "null",
    "#t",
    "'q",
    "(a)",
    "a b",
    "C:\\dir\\f",
];

fn rand_string(rng: &mut Rng) -> String {
    if rng.chance(60) {
        return rng.pick(NASTY).to_string();
    }
    let mut s = String::new();
    for _ in 0..rng.below(8) {
        let c = match rng.below(5) {
            0 => rng.below(0x80) as u32,
            1 => rng.below(0x800) as u32,
            2 => rng.below(0x3100) as u32,
            3 => 0xe000 + rng.below(0x2000) as u32,
            _ => rng.below(0x110000) as u32,
        };
        if let Some(c) = char::from_u32(c) {
            s.push(c);
        }
    }
    s
}

/// Scheme string literal with a random mix of raw and escaped characters.
fn string_literal(rng: &mut Rng, text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        let code = ch as u32;
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' if rng.chance(50) => out.push_str("\\n"),
            '\t' if rng.chance(50) => out.push_str("\\t"),
            '\r' if rng.chance(50) => out.push_str("\\r"),
            _ if rng.chance(15) && code < 0x100 => write!(out, "\\x{code:02x}").unwrap(),
            _ if rng.chance(15) && code < 0x10000 => write!(out, "\\u{code:04X}").unwrap(),
            _ if rng.chance(15) => write!(out, "\\U{code:06x}").unwrap(),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn rand_int(rng: &mut Rng) -> String {
    let mut s = String::new();
    match rng.below(4) {
        0 => s.push('-'),
        1 => s.push('+'),
        _ => {}
    }
    if rng.chance(20) {
        s.push_str(&"0".repeat(rng.below(4)));
    }
    let len = if rng.chance(20) {
        rng.below(40)
    } else {
        rng.below(8)
    } + 1;
    for _ in 0..len {
        s.push((b'0' + rng.below(10) as u8) as char);
    }
    s
}

fn rand_float(rng: &mut Rng) -> String {
    match rng.below(4) {
        0 => {
            // Any finite double through Rust's shortest formatting.
            let value = f64::from_bits(rng.next());
            if value.is_finite() && value != 0.0 {
                return if rng.chance(50) {
                    format!("{value:e}")
                } else {
                    format!("{value:?}")
                };
            }
            "0.5".into()
        }
        1 => {
            // Grid over digit count and decimal point position.
            let digits: String = (0..rng.below(17) + 1)
                .map(|_| (b'1' + rng.below(9) as u8) as char)
                .collect();
            format!("0.{digits}e{}", rng.below(60) as i32 - 30)
        }
        2 => {
            let sign = if rng.chance(30) { "-" } else { "" };
            let int: String = (0..rng.below(6))
                .map(|_| (b'0' + rng.below(10) as u8) as char)
                .collect();
            let frac: String = (0..rng.below(25))
                .map(|_| (b'0' + rng.below(10) as u8) as char)
                .collect();
            let exp = if rng.chance(50) {
                format!(
                    "{}{}{}",
                    rng.pick(&["e", "E"]),
                    rng.pick(&["", "+", "-"]),
                    rng.below(30)
                )
            } else {
                String::new()
            };
            format!("{sign}{int}.{frac}{exp}")
        }
        _ => format!(
            "{}{}e{}",
            rand_int(rng).trim_start_matches(['+', '-']),
            rng.pick(&["", ".5", ".0"]),
            rng.below(330) as i32 - 20
        ),
    }
}

const SYMS: &[&str] = &[
    "null",
    "a",
    "foo-bar",
    "x1",
    "->",
    "+",
    "-",
    "...",
    "e1",
    "nan.0",
    "inf.0",
    "A",
    "ok",
    "error",
    "action",
    "status",
    "windows",
    "groups",
    "title",
    "geometry",
    "type",
    "value",
    "enum",
    "default",
    "stage",
    "k",
    "unspecified",
    "quote",
    "a.b",
    "a:b",
    "+a",
    "-e1",
    "1+",
    "+i",
    ".a",
    "a:",
    "#a",
    "a|b",
    "a'b",
    "+inf.0",
    "1",
    "é",
    "a,b",
    "a@b",
];

fn rand_atom(rng: &mut Rng) -> String {
    match rng.below(10) {
        0 => rng.pick(&["#t", "#f", "#true", "#false"]).to_string(),
        1 | 2 => rand_int(rng),
        3 => rand_float(rng),
        4..=6 => {
            let s = rand_string(rng);
            string_literal(rng, &s)
        }
        _ => rng.pick(SYMS).to_string(),
    }
}

fn pad(rng: &mut Rng) -> &'static str {
    const PADS: &[&str] = &[" ", " ", " ", "  ", "\n", "\t", " ; c\n", "\r\n", "\u{c}"];
    PADS[rng.below(PADS.len())]
}

fn rand_datum(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 || rng.chance(45) {
        return rand_atom(rng);
    }
    let n = rng.below(5);
    let items: Vec<String> = (0..n).map(|_| rand_datum(rng, depth - 1)).collect();
    match rng.below(12) {
        0 => format!("#({})", items.join(" ")),
        1 if n > 0 => format!("({} . {})", items.join(" "), rand_datum(rng, depth - 1)),
        2 if n > 0 => format!("({} . ({}))", items[0], items[1..].join(" ")),
        3 => format!("'{}", rand_datum(rng, depth - 1)),
        4 => format!(
            "{}{}",
            rng.pick(&["`", ",", ",@", "' "]),
            rand_datum(rng, depth - 1)
        ),
        _ => {
            let sep = pad(rng);
            format!(
                "({}{}{})",
                rng.pick(&["", " ", "\n"]),
                items.join(sep),
                rng.pick(&["", " "])
            )
        }
    }
}

/// Alist-shaped data for the JSON projector's record kinds.
fn rand_record(rng: &mut Rng, kind: &str, depth: usize) -> String {
    let keys: &[&str] = match kind {
        "desktop" => &[
            "groups",
            "windows",
            "outputs",
            "layout-definitions",
            "layouts",
            "title",
            "geometry",
        ],
        "group" => &["frames", "trees", "name", "layouts"],
        "window" => &[
            "locations",
            "geometry",
            "float-geometry",
            "title",
            "app-id",
            "effects",
        ],
        "windows" => &["windows", "count"],
        "capabilities" => &[
            "actions",
            "tools",
            "version",
            "schema-types",
            "schema-constructors",
        ],
        "description" => &[
            "parameters",
            "examples",
            "preconditions",
            "result-schema",
            "name",
            "arguments",
        ],
        "parameter" => &["type", "default", "enum", "name", "arguments"],
        "events" => &["events", "cursor"],
        "event" => &["arguments", "name", "time"],
        "action" => &["status", "error", "value", "effects"],
        "action-error" => &["details", "code", "message"],
        "frame" => &["windows", "geometry"],
        "metadata" => &["stage", "outcome"],
        _ => &[
            "a",
            "b",
            "title",
            "geometry",
            "arguments",
            "windows",
            "type",
            "value",
            "enum",
        ],
    };
    let n = rng.below(5);
    let mut entries = Vec::new();
    for _ in 0..n {
        let key = if rng.chance(95) {
            rng.pick(keys).to_string()
        } else {
            rand_atom(rng)
        };
        let sub = match (kind, key.as_str()) {
            ("desktop", "groups") => Some("group"),
            ("desktop", "windows") | ("windows", "windows") => Some("window"),
            ("desktop", "outputs") | ("capabilities", "actions" | "tools") => Some("summary"),
            ("group", "frames") => Some("frame"),
            ("window", "locations") => Some("location"),
            ("description", "parameters") => Some("parameter"),
            ("events", "events") => Some("event"),
            _ => None,
        };
        let value = if let Some(sub) = sub.filter(|_| depth > 0 && rng.chance(90)) {
            let count = rng.below(4);
            let items: Vec<String> = (0..count)
                .map(|_| rand_record(rng, sub, depth - 1))
                .collect();
            match rng.below(10) {
                0 => format!("#({})", items.join(" ")),
                1 => "#f".into(),
                _ => format!("({})", items.join(" ")),
            }
        } else if depth > 0
            && rng.chance(20)
            && matches!(kind, "action" | "parameter" | "description")
        {
            let sub = rng.pick(&["action-error", "parameter", "metadata"]);
            rand_record(rng, sub, depth - 1)
        } else {
            rand_datum(rng, 2)
        };
        entries.push(match rng.below(14) {
            0 => format!("({key} {value} {value})"),
            1 => format!("({key})"),
            _ => format!("({key} . {value})"),
        });
    }
    if rng.chance(3) {
        entries.push(rand_atom(rng));
    }
    if rng.chance(2) {
        return "#f".into();
    }
    format!("({})", entries.join(" "))
}

fn rand_error(rng: &mut Rng) -> String {
    let meta = rand_record(rng, "metadata", 1);
    let msg = rand_string(rng);
    let msg = string_literal(rng, &msg);
    let args = rand_datum(rng, 2);
    let code = rng.pick(&["ipc-error", "wrong-type", "null", "system-error"]);
    match rng.below(10) {
        0 => format!("(error {code})"),
        1 => format!("(error {code} {args})"),
        2 => format!("(error {code} {args} 5 \"\" {meta})"),
        3 => format!("(error {code} {args} {msg} \"\" . {meta})"),
        4 => format!("(error {code} {args} {msg} \"\")"),
        _ => format!("(error {code} {args} {msg} \"bt\" {meta})"),
    }
}

fn mutate(rng: &mut Rng, text: &str) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return "(".into();
    }
    let at = rng.below(chars.len());
    let noise = [
        '(', ')', '"', '\'', '`', ',', '#', '.', ';', '\\', '[', ']', '{', '|', 'a', '1', ' ',
        '\n', '@', ':',
    ];
    match rng.below(3) {
        0 => {
            chars.remove(at);
        }
        1 => chars.insert(at, *rng.pick(&noise)),
        _ => chars[at] = *rng.pick(&noise),
    }
    chars.into_iter().collect()
}

const KINDS: &[&str] = &[
    "desktop",
    "windows",
    "capabilities",
    "description",
    "search",
    "request",
    "events",
    "action",
    "raw",
    "ipc-error",
    "group",
    "window",
    "parameter",
    "event",
    "frame",
    "x",
];

struct Case {
    text: String,
    kinds: Vec<&'static str>,
}

fn corpus() -> Vec<Case> {
    let seed = std::env::var("SEXP_TEST_SEED")
        .ok()
        .and_then(|v| v.parse().ok());
    let mut rng = Rng(seed.unwrap_or(0x9e37_79b9_7f4a_7c15));
    let mut cases = Vec::new();
    let all = |text: String| Case {
        text,
        kinds: KINDS.to_vec(),
    };
    for _ in 0..1500 {
        let text = rand_datum(&mut rng, 4);
        cases.push(all(text));
    }
    for _ in 0..1800 {
        let kind = *rng.pick(&KINDS[..9]);
        let text = if kind == "ipc-error" {
            rand_error(&mut rng)
        } else {
            rand_record(&mut rng, kind, 3)
        };
        cases.push(all(text));
    }
    for _ in 0..1200 {
        let base = if rng.chance(50) {
            rand_datum(&mut rng, 3)
        } else {
            rand_record(&mut rng, "desktop", 2)
        };
        let text = mutate(&mut rng, &base);
        cases.push(Case {
            text,
            kinds: vec!["raw", "desktop"],
        });
    }
    for _ in 0..4000 {
        let text = if rng.chance(70) {
            rand_float(&mut rng)
        } else {
            rand_int(&mut rng)
        };
        cases.push(Case {
            text,
            kinds: vec!["raw"],
        });
    }
    // Every assigned code point once, in strings of 200, through `write`.
    let mut chunk = String::new();
    for code in 0..0x110000u32 {
        let Some(ch) = char::from_u32(code) else {
            continue;
        };
        if sexp::string(&ch.to_string()).is_none() {
            continue;
        }
        chunk.push(ch);
        if chunk.chars().count() == 200 {
            let text = string_literal(&mut Rng(1), &chunk);
            cases.push(Case {
                text,
                kinds: vec!["raw"],
            });
            chunk.clear();
        }
    }
    cases
}

const GUILE_SCRIPT: &str = r#"
(use-modules (minde control-json))
(define (read-one-datum text)
  (catch #t
    (lambda ()
      (with-fluids ((read-eval? #f))
        (call-with-input-string text
          (lambda (port)
            (let ((value (read port)))
              (when (or (eof-object? value) (not (eof-object? (read port))))
                (throw 'client-error "expected exactly one Scheme datum"))
              value)))))
    (lambda (key . args) (throw 'client-error "invalid Scheme datum"))))
(define (one-line s) s)
(let* ((args (command-line))
       (in (open-input-file (cadr args) #:encoding "UTF-8"))
       (out (open-output-file (caddr args) #:encoding "UTF-8")))
  (let loop ((case (read in)))
    (unless (eof-object? case)
      (let* ((text (car case))
             (datum (catch #t (lambda () (list (read-one-datum text))) (lambda _ #f))))
        (if (not datum)
            (begin (display "READERR\n" out))
            (begin
              (write (car datum) out) (newline out)
              (write (call-with-output-string (lambda (p) (display (car datum) p))) out)
              (newline out)
              (for-each
               (lambda (kind)
                 (display
                  (catch #t
                    (lambda () (control-json (car datum) kind))
                    (lambda _ "ERR"))
                  out)
                 (newline out))
               (cdr case)))))
      (loop (read in)))))
"#;

fn guile_available() -> bool {
    std::process::Command::new("guile")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn scheme_literal(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                write!(out, "\\x{:02x}", c as u32).unwrap()
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[test]
fn differential_against_guile() {
    if !guile_available() {
        eprintln!("SKIP: guile not on PATH");
        return;
    }
    let root = option_env!("CARGO_MANIFEST_DIR").unwrap_or(".");
    let dir = std::env::temp_dir().join(format!("mindectl-ipc-sexp-{}", std::process::id()));
    use std::os::unix::fs::DirBuilderExt;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());
    let cases = corpus();
    // Only texts Rust models go to Guile.
    let mut plan = Vec::new();
    let (mut exotic, mut invalid, mut fast) = (0, 0, 0);
    for case in &cases {
        match read_one(&case.text) {
            Err(ReadError::Exotic) => exotic += 1,
            Err(ReadError::Invalid) => {
                invalid += 1;
                plan.push((case, None));
            }
            Ok(datum) => {
                fast += 1;
                plan.push((case, Some(datum)));
            }
        }
    }
    let mut input = String::new();
    for (case, datum) in &plan {
        let kinds = if datum.is_some() {
            case.kinds.join(" ")
        } else {
            String::new()
        };
        writeln!(input, "({} {kinds})", scheme_literal(&case.text)).unwrap();
    }
    let (cases_path, script_path, out_path) = (
        dir.join("cases.scm"),
        dir.join("run.scm"),
        dir.join("out.txt"),
    );
    std::fs::write(&cases_path, input).unwrap();
    std::fs::write(&script_path, GUILE_SCRIPT).unwrap();
    let status = std::process::Command::new("guile")
        .current_dir(root)
        .env("GUILE_AUTO_COMPILE", "0")
        .args(["--no-auto-compile", "-L", "scheme", "-s"])
        .arg(&script_path)
        .arg(&cases_path)
        .arg(&out_path)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "guile failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let output = std::fs::read_to_string(&out_path).unwrap();
    let mut lines = output.lines();
    let mut failures = Vec::new();
    for (case, datum) in &plan {
        let first = lines.next().expect("guile output ended early");
        let Some(datum) = datum else {
            if first != "READERR" {
                failures.push(format!("{:?}: Rust Invalid, Guile read {first}", case.text));
            }
            continue;
        };
        let written = to_written(datum);
        if first != written {
            failures.push(format!(
                "{:?}:\n  guile {first}\n  rust  {written}",
                case.text
            ));
            // Resynchronise: Guile printed one line per kind unless the read failed.
            if first != "READERR" {
                for _ in 0..=case.kinds.len() {
                    lines.next();
                }
            }
            continue;
        }
        let shown_want = lines.next().expect("guile output ended early");
        let mut shown = String::new();
        sexp::display(datum, &mut shown);
        let shown_got = to_written(&Datum::Str(shown));
        if shown_got != shown_want {
            failures.push(format!(
                "{:?} [display]:\n  guile {shown_want}\n  rust  {shown_got}",
                case.text
            ));
        }
        for kind in &case.kinds {
            let want = lines.next().expect("guile output ended early");
            let got = match json::control_json(datum, kind) {
                Ok(text) => text,
                Err(_) => "ERR".to_string(),
            };
            if got != want {
                failures.push(format!(
                    "{:?} [{kind}]:\n  guile {want}\n  rust  {got}",
                    case.text
                ));
            }
        }
    }
    eprintln!(
        "differential: {} cases, fast path {fast}, exotic {exotic}, invalid {invalid} ({:.0}% fast)",
        cases.len(),
        100.0 * fast as f64 / cases.len() as f64
    );
    for failure in failures.iter().take(15) {
        eprintln!("{failure}");
    }
    assert!(failures.is_empty(), "{} mismatches", failures.len());
}

#[test]
fn float_ties_are_left_to_guile() {
    assert_eq!(code("-933691087693022.3"), Err(ReadError::Exotic));
    assert_eq!(code("1234567890123456.75"), Err(ReadError::Exotic));
    assert_eq!(rt("0.30000000000000004"), "0.30000000000000004");
}
