//! The command lines the brain sends in `computer.commands` (canonical form,
//! the same grammar as the Python and Swift parsers):
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]    double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                       type "text"
//! press KEY[+KEY]     hold KEY | release KEY                 wait MS
//! press #N            type #N "text"                         focus #N
//! open "App"         (launch or bring forward an installed app: [`parse_open`])
//! inspect/say/done/note/task/point ...   (no input: acknowledged as noop)
//! ```

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Move { x: i64, y: i64 },
    Click { x: i64, y: i64, button: Button, count: u32 },
    Double { x: i64, y: i64 },
    Drag { x1: i64, y1: i64, x2: i64, y2: i64 },
    Scroll { x: i64, y: i64, dx: i64, dy: i64 },
    Type { text: String },
    Press { keys: Vec<String> },
    Hold { key: String },
    Release { key: String },
    Wait { ms: u64 },
    PressElement { n: u32 },
    TypeElement { n: u32, text: String },
    FocusElement { n: u32 },
    /// say, done, note, task, inspect, point: nothing is posted.
    NoInput { verb: String },
}

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u64 = 10_000;
pub const MAX_OPEN_CHARS: usize = 256;

/// `open "App"`: Some(Ok(name)) for a well-formed open line, Some(Err) for a
/// malformed one, None for any other verb. Kept apart from [`Line`] so event
/// planning (`plan.rs`) is untouched: an open line is never planned as input
/// events, the session hands the name to the client's launcher.
pub fn parse_open(line: &str) -> Option<Result<String, String>> {
    let line = line.trim();
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if verb != "open" {
        return None;
    }
    Some((|| {
        let (name, tail) = unquote(rest)?;
        if !tail.trim().is_empty() {
            return Err("text after the closing quote".to_string());
        }
        let name = name.trim().to_string();
        if name.is_empty() || name.chars().count() > MAX_OPEN_CHARS || name.chars().any(char::is_control) {
            return Err("bad app name".to_string());
        }
        Ok(name)
    })())
}

impl Line {
    pub fn is_element(&self) -> bool {
        matches!(self, Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. })
    }
    /// The frame-pixel point a pointer line acts on (first point for drag).
    pub fn point(&self) -> Option<(i64, i64)> {
        match *self {
            Line::Move { x, y } | Line::Click { x, y, .. } | Line::Double { x, y } | Line::Scroll { x, y, .. } => {
                Some((x, y))
            }
            Line::Drag { x1, y1, .. } => Some((x1, y1)),
            _ => None,
        }
    }
    pub fn posts_input(&self) -> bool {
        !matches!(self, Line::NoInput { .. } | Line::Wait { .. })
    }
}

fn int(tok: Option<&str>) -> Result<i64, String> {
    tok.ok_or("missing number")?.parse::<i64>().map_err(|_| "not a number".to_string())
}

fn element_id(tok: &str) -> Option<Result<u32, String>> {
    let digits = tok.strip_prefix('#')?;
    Some(match digits.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) => Ok(n),
        _ => Err("bad element id".into()),
    })
}

/// Parse one double-quoted string with `\\ \" \n \t` escapes. Returns (text, rest).
pub fn unquote(s: &str) -> Result<(String, &str), String> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    if !matches!(chars.next(), Some((_, '"'))) {
        return Err("expected a quoted string".into());
    }
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &s[i + 1..])),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, c @ ('"' | '\\'))) => out.push(c),
                _ => return Err("bad escape".into()),
            },
            c => out.push(c),
        }
    }
    Err("unterminated string".into())
}

pub fn parse(line: &str) -> Result<Line, String> {
    let line = line.trim();
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let mut toks = rest.split_whitespace();
    let parsed = match verb {
        "move" => Line::Move { x: int(toks.next())?, y: int(toks.next())? },
        "click" => {
            if let Some(n) = toks.clone().next().and_then(element_id) {
                return Ok(Line::PressElement { n: n? });
            }
            let (x, y) = (int(toks.next())?, int(toks.next())?);
            let mut button = Button::Left;
            let mut count = 1;
            for t in toks.by_ref() {
                match t {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    t if t.starts_with('x') => {
                        count = t[1..].parse::<u32>().map_err(|_| "bad click count")?;
                        if !(1..=3).contains(&count) {
                            return Err("click count must be 1 to 3".into());
                        }
                    }
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            Line::Click { x, y, button, count }
        }
        "double" => Line::Double { x: int(toks.next())?, y: int(toks.next())? },
        "drag" => Line::Drag { x1: int(toks.next())?, y1: int(toks.next())?, x2: int(toks.next())?, y2: int(toks.next())? },
        "scroll" => Line::Scroll { x: int(toks.next())?, y: int(toks.next())?, dx: int(toks.next())?, dy: int(toks.next())? },
        "type" => {
            if let Some(first) = rest.split_whitespace().next()
                && let Some(n) = element_id(first)
            {
                let (text, tail) = unquote(&rest[first.len()..])?;
                if !tail.trim().is_empty() {
                    return Err("text after the closing quote".into());
                }
                return check_len(Line::TypeElement { n: n?, text });
            }
            let (text, tail) = unquote(rest)?;
            if !tail.trim().is_empty() {
                return Err("text after the closing quote".into());
            }
            return check_len(Line::Type { text });
        }
        "press" => {
            let combo = toks.next().ok_or("missing key")?;
            if let Some(n) = element_id(combo) {
                return Ok(Line::PressElement { n: n? });
            }
            let keys: Vec<String> = combo.split('+').map(|k| k.to_ascii_lowercase()).collect();
            if keys.iter().any(String::is_empty) {
                return Err("empty key in combo".into());
            }
            Line::Press { keys }
        }
        "focus" => match toks.next().and_then(element_id) {
            Some(n) => Line::FocusElement { n: n? },
            None => return Err("focus needs #N".into()),
        },
        "hold" => Line::Hold { key: toks.next().ok_or("missing key")?.to_ascii_lowercase() },
        "release" => Line::Release { key: toks.next().ok_or("missing key")?.to_ascii_lowercase() },
        "wait" => {
            let ms = int(toks.next())?;
            if !(0..=MAX_WAIT_MS as i64).contains(&ms) {
                return Err("wait out of range".into());
            }
            return Ok(Line::Wait { ms: ms as u64 });
        }
        "inspect" | "say" | "done" | "note" | "task" | "point" => return Ok(Line::NoInput { verb: verb.into() }),
        "" => return Err("empty line".into()),
        other => return Err(format!("unknown verb {other}")),
    };
    if toks.next().is_some() {
        return Err("too many arguments".into());
    }
    Ok(parsed)
}

fn check_len(line: Line) -> Result<Line, String> {
    match &line {
        Line::Type { text } | Line::TypeElement { text, .. } if text.chars().count() > MAX_TYPE_CHARS => {
            Err("text too long".into())
        }
        _ => Ok(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_demo_script_and_elements() {
        assert_eq!(parse("move 640 360").unwrap(), Line::Move { x: 640, y: 360 });
        assert_eq!(
            parse("click 640 360 right x2").unwrap(),
            Line::Click { x: 640, y: 360, button: Button::Right, count: 2 }
        );
        assert_eq!(parse(r#"type "hello \"you\"\n""#).unwrap(), Line::Type { text: "hello \"you\"\n".into() });
        assert_eq!(parse("press cmd+Space").unwrap(), Line::Press { keys: vec!["cmd".into(), "space".into()] });
        assert_eq!(parse("press #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse("click #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse(r#"type #2 "Jev""#).unwrap(), Line::TypeElement { n: 2, text: "Jev".into() });
        assert_eq!(parse("focus #9").unwrap(), Line::FocusElement { n: 9 });
        assert_eq!(parse(r#"say "This is a dry run.""#).unwrap(), Line::NoInput { verb: "say".into() });
        assert_eq!(parse("drag 1 2 3 4").unwrap().point(), Some((1, 2)));
        assert_eq!(parse_open(r#"open "Kate""#), Some(Ok("Kate".into())));
        assert_eq!(parse_open(r#"  open " System Settings ""#), Some(Ok("System Settings".into())));
        assert_eq!(parse_open("click 1 2"), None);
        for bad in ["open Kate", r#"open """#, "open \"a\nb\"", r#"open "Kate" now"#, "open"] {
            assert!(matches!(parse_open(bad), Some(Err(_))), "{bad}");
        }
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in ["", "click", "click 1", "click 1 2 sideways", "click 1 2 x9", "type hello", r#"type "a" b"#,
                    "press", "press a++b", "focus 3", "press #0", "wait 99999", "rm -rf /", "move 1 2 3"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!("type \"{}\"", "a".repeat(MAX_TYPE_CHARS + 1));
        assert!(parse(&long).is_err());
    }
}
