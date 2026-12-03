use oxidepm_adapter_proto::limits::Limits;
use oxidepm_adapter_sdk::{Host, HostError};

use crate::scrub::clean_line;

/// Report an adapter decision the daemon cannot observe. Use adapter-authored text
/// that contains no values, peer text or paths outside the adapter state directory.
pub async fn audit_note(host: &Host, text: &str) -> Result<(), HostError> {
    host.audit_note(note_text(text)).await
}

fn note_text(text: &str) -> String {
    clean_line(text, Limits::PROTOCOL_1.audit_note_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_note_is_cleaned_and_cut() {
        let clean = "é".repeat(256);
        let text = format!("\x1b\u{202e}\r\n{clean}!");
        assert_eq!(note_text(&text), clean);
    }
}
