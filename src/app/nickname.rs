use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use uuid::Uuid;

use super::App;
use crate::input::Input;

pub(crate) struct NicknameEditor {
    id: Uuid,
    pub contact: String,
    pub input: Input,
    pub error: Option<&'static str>,
}

impl App {
    pub fn is_editing_nickname(&self) -> bool {
        self.nickname.is_some()
    }

    pub(super) fn edit_nickname(&mut self) {
        let Some(channel) = self.selected_channel() else {
            return;
        };
        let Some(id) = channel.user_id().filter(|id| *id != self.user_id) else {
            return;
        };
        let mut input = Input::default();
        if let Some(alias) = self.config.aliases.get(&id.to_string()) {
            input.data = alias.as_ref().to_owned();
            input.on_end();
        }
        self.nickname = Some(NicknameEditor {
            id,
            contact: strip_ansi_escapes::strip_str(&channel.name),
            input,
            error: None,
        });
    }

    pub(super) fn nickname_key(&mut self, key: KeyEvent) {
        let Some(editor) = self.nickname.as_mut() else {
            return;
        };
        editor.error = None;
        let input = &mut editor.input;
        match key.code {
            KeyCode::Esc => self.nickname = None,
            KeyCode::Enter => {
                let Some(path) = &self.config_path else {
                    editor.error = Some("No configuration file found");
                    return;
                };
                let name = input.data.trim();
                if name.chars().any(char::is_control) {
                    editor.error = Some("Use a single line without control characters");
                } else if self.config.save_nickname(path, editor.id, name).is_ok() {
                    self.nickname = None;
                } else {
                    editor.error = Some("Not saved · Check gurk.toml and its permissions");
                }
            }
            KeyCode::Backspace => input.on_backspace(),
            KeyCode::Delete => input.on_delete(),
            KeyCode::Left => input.on_left(),
            KeyCode::Right => input.on_right(),
            KeyCode::Home => input.on_home(),
            KeyCode::End => input.on_end(),
            KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => match c {
                'a' => input.on_home(),
                'e' => input.on_end(),
                'u' => input.on_delete_line(),
                'w' => input.on_delete_word(),
                'c' => self.nickname = None,
                _ => {}
            },
            KeyCode::Char(c) if !c.is_control() && !key.modifiers.contains(KeyModifiers::ALT) => {
                input.put_char(c)
            }
            _ => {}
        }
    }
}
