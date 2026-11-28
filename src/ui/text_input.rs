use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// GUI-grade single-line text input with full editing controls:
/// Ctrl+A (Select All), Backspace, Delete, Ctrl+Backspace / Ctrl+W,
/// Ctrl+U, Ctrl+K, Left/Right/Home/End, and visual selection highlight.
#[derive(Debug, Clone)]
pub struct TextInput {
    value: String,
    /// Cursor position in character indices (0..=chars.len()).
    cursor: usize,
    /// When true, the entire string is selected (e.g. via Ctrl+A).
    /// Any edit (char, Backspace, Delete) replaces or clears the selection.
    selected_all: bool,
    numeric_only: bool,
    max_len: usize,
}

impl TextInput {
    pub fn new(initial: &str, numeric_only: bool, max_len: usize) -> Self {
        let value = initial.to_string();
        let cursor = value.chars().count();
        Self {
            value,
            cursor,
            selected_all: false,
            numeric_only,
            max_len,
        }
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn set_value(&mut self, s: &str) {
        self.value = s.to_string();
        self.cursor = self.value.chars().count();
        self.selected_all = false;
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
        self.selected_all = false;
    }

    pub fn select_all(&mut self) {
        if !self.value.is_empty() {
            self.selected_all = true;
            self.cursor = self.value.chars().count();
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected_all = false;
    }

    /// Returns true if the key event was handled by this text input.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        match key.code {
            // Ctrl+A: Select All
            KeyCode::Char('a') | KeyCode::Char('A') if ctrl => {
                self.select_all();
                true
            }
            // Ctrl+U: Clear from start to cursor (or clear all if selected)
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                if self.selected_all {
                    self.clear();
                } else {
                    let byte_idx = self.char_to_byte(self.cursor);
                    self.value.drain(..byte_idx);
                    self.cursor = 0;
                }
                true
            }
            // Ctrl+K: Clear from cursor to end
            KeyCode::Char('k') | KeyCode::Char('K') if ctrl => {
                if self.selected_all {
                    self.clear();
                } else {
                    let byte_idx = self.char_to_byte(self.cursor);
                    self.value.truncate(byte_idx);
                }
                true
            }
            // Ctrl+W or Ctrl+Backspace: Delete word backward
            KeyCode::Char('w') | KeyCode::Char('W') if ctrl => {
                self.delete_word_backward();
                true
            }
            KeyCode::Backspace if ctrl => {
                self.delete_word_backward();
                true
            }
            // Backspace
            KeyCode::Backspace => {
                if self.selected_all {
                    self.clear();
                } else if self.cursor > 0 {
                    let end = self.char_to_byte(self.cursor);
                    let start = self.char_to_byte(self.cursor - 1);
                    self.value.drain(start..end);
                    self.cursor -= 1;
                }
                true
            }
            // Delete
            KeyCode::Delete => {
                if self.selected_all {
                    self.clear();
                } else {
                    let len = self.value.chars().count();
                    if self.cursor < len {
                        let start = self.char_to_byte(self.cursor);
                        let end = self.char_to_byte(self.cursor + 1);
                        self.value.drain(start..end);
                    }
                }
                true
            }
            // Cursor navigation
            KeyCode::Left => {
                if self.selected_all {
                    self.selected_all = false;
                    self.cursor = 0;
                } else if self.cursor > 0 {
                    self.cursor -= 1;
                }
                true
            }
            KeyCode::Right => {
                let len = self.value.chars().count();
                if self.selected_all {
                    self.selected_all = false;
                    self.cursor = len;
                } else if self.cursor < len {
                    self.cursor += 1;
                }
                true
            }
            KeyCode::Home => {
                self.selected_all = false;
                self.cursor = 0;
                true
            }
            KeyCode::End => {
                self.selected_all = false;
                self.cursor = self.value.chars().count();
                true
            }
            // Character insertion
            KeyCode::Char(c) if !ctrl => {
                if self.numeric_only && !c.is_ascii_digit() {
                    return true;
                }
                if self.selected_all {
                    self.clear();
                }
                if self.value.chars().count() < self.max_len {
                    let byte_idx = self.char_to_byte(self.cursor);
                    self.value.insert(byte_idx, c);
                    self.cursor += 1;
                }
                true
            }
            _ => false,
        }
    }

    fn delete_word_backward(&mut self) {
        if self.selected_all {
            self.clear();
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.value.chars().collect();
        let mut new_cur = self.cursor;
        while new_cur > 0 && chars[new_cur - 1].is_whitespace() {
            new_cur -= 1;
        }
        while new_cur > 0 && !chars[new_cur - 1].is_whitespace() {
            new_cur -= 1;
        }
        let start = self.char_to_byte(new_cur);
        let end = self.char_to_byte(self.cursor);
        self.value.drain(start..end);
        self.cursor = new_cur;
    }

    fn char_to_byte(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or_else(|| self.value.len())
    }

    /// Render the input line with placeholder, selection highlight (Ctrl+A), and block cursor when focused.
    pub fn render_line(&self, focused: bool, placeholder: &str) -> Line<'static> {
        if self.value.is_empty() {
            if focused {
                return Line::from(vec![
                    Span::styled(
                        " ",
                        Style::default().bg(Color::Cyan).fg(Color::Black),
                    ),
                    Span::styled(
                        placeholder.to_string(),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]);
            }
            return Line::from(Span::styled(
                placeholder.to_string(),
                Style::default().fg(Color::DarkGray),
            ));
        }

        if focused && self.selected_all {
            return Line::from(Span::styled(
                self.value.clone(),
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        if !focused {
            return Line::from(Span::styled(
                self.value.clone(),
                Style::default().fg(Color::White),
            ));
        }

        let byte_idx = self.char_to_byte(self.cursor);
        let before = self.value[..byte_idx].to_string();
        let mut rest_chars = self.value[byte_idx..].chars();
        let cur_char = rest_chars
            .next()
            .map(|c| c.to_string())
            .unwrap_or_else(|| " ".to_string());
        let after: String = rest_chars.collect();

        let mut spans = Vec::new();
        if !before.is_empty() {
            spans.push(Span::styled(before, Style::default().fg(Color::White)));
        }
        spans.push(Span::styled(
            cur_char,
            Style::default()
                .bg(Color::Cyan)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ));
        if !after.is_empty() {
            spans.push(Span::styled(after, Style::default().fg(Color::White)));
        }

        Line::from(spans)
    }
}
