use std::iter::Peekable;
use std::str::Chars;

use oxidepm_adapter_kit::scrub::clean_line;

use crate::{Error, HARD_CAP};

/// Clean UTF-8 into one line before constructing the paste frame.
pub fn sanitize(text: &[u8], limit: usize) -> Result<String, Error> {
    if !(1..=HARD_CAP).contains(&limit) {
        return Err(Error::InvalidLimit);
    }
    if text.len() > limit {
        return Err(Error::TooLarge);
    }
    let text = std::str::from_utf8(text).map_err(|_| Error::InvalidUtf8)?;
    let mut input = text.chars().peekable();
    let mut output = String::with_capacity(text.len());
    while let Some(ch) = input.next() {
        match ch {
            '\x1b' => escape(&mut input),
            '\u{009b}' => csi(&mut input),
            '\u{009d}' => control_string(&mut input, true),
            '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => control_string(&mut input, false),
            '\t' | '\r' | '\n' | '\x0b' | '\x0c' | '\u{0085}' | '\u{2028}' | '\u{2029}' => {
                output.push(' ')
            }
            ch if invisible(ch) => {}
            ch => output.push(ch),
        }
    }
    let output = clean_line(&output, limit);
    if output.trim().is_empty() {
        return Err(Error::Empty);
    }
    Ok(output)
}

fn escape(input: &mut Peekable<Chars<'_>>) {
    match input.peek() {
        Some('[') => {
            input.next();
            csi(input);
        }
        Some(']') => {
            input.next();
            control_string(input, true);
        }
        Some('P' | 'X' | '^' | '_') => {
            input.next();
            control_string(input, false);
        }
        _ => {
            while input.next_if(|ch| matches!(ch, ' '..='/')).is_some() {}
            input.next_if(|ch| matches!(ch, '0'..='~'));
        }
    }
}

fn csi(input: &mut Peekable<Chars<'_>>) {
    while input.next_if(|ch| matches!(ch, ' '..='?')).is_some() {}
    input.next_if(|ch| matches!(ch, '@'..='~'));
}

fn control_string(input: &mut Peekable<Chars<'_>>, osc: bool) {
    while let Some(ch) = input.next() {
        if ch == '\u{009c}'
            || (osc && ch == '\x07')
            || (ch == '\x1b' && input.next_if_eq(&'\\').is_some())
        {
            break;
        }
    }
}

// Default-ignorable formatting characters, including directional controls, joiners,
// fillers and variation selectors. Preserve visible Unicode text.
fn invisible(ch: char) -> bool {
    matches!(ch,
        '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}'..='\u{1160}' |
        '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' |
        '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' |
        '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' |
        '\u{13430}'..='\u{13455}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' |
        '\u{e0000}'..='\u{e0fff}'
    )
}
