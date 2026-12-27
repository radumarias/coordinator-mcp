//! Text that crosses from one agent to another, or to a terminal.

/// Leaves out control characters, except line breaks and tabs. Typed into a terminal, they act as
/// key presses, so an agent could use them to steer another one.
pub fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}
