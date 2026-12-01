//! Remove terminal sequences and invisible formatting from published text.

pub fn text(input: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut chars = input.chars().peekable();
    let mut space = false;
    let mut length = 0;
    while let Some(mut ch) = chars.next() {
        if ch == '\x1b' {
            ch = match chars.peek() {
                Some('[') => '\u{009b}',
                Some(']') => '\u{009d}',
                _ => continue,
            };
            chars.next();
        }
        match ch {
            '\u{009b}' => {
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            '\u{009d}' => {
                while let Some(ch) = chars.next() {
                    if matches!(ch, '\x07' | '\u{009c}') {
                        break;
                    }
                    if ch == '\x1b' && chars.next_if_eq(&'\\').is_some() {
                        break;
                    }
                }
            }
            '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200b}'..='\u{200f}'
            | '\u{feff}' => {}
            ch if ch.is_whitespace() => space = length != 0,
            ch if ch.is_control() => {}
            ch => {
                if length + usize::from(space) >= max_chars {
                    break;
                }
                if space {
                    output.push(' ');
                    length += 1;
                    space = false;
                }
                output.push(ch);
                length += 1;
            }
        }
    }
    output
}
