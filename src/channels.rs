use std::cmp::Reverse;

use ratatui::widgets::ListState;

use crate::app::App;
use crate::data::ChannelId;
use crate::input::Input;

#[derive(Default)]
pub(crate) struct SelectChannel {
    pub is_shown: bool,
    pub input: Input,
    pub state: ListState,
    items: Vec<ItemData>,
    filtered_index: Vec<usize /* index into items */>,
}

pub(crate) struct ItemData {
    pub channel_id: ChannelId,
    pub name: String,
    original_name: String,
}

impl SelectChannel {
    pub fn new(app: &App) -> Self {
        let mut items: Vec<_> = app
            .channels()
            .iter()
            .map(|channel| ItemData {
                channel_id: channel.id,
                name: app.channel_name(channel).into_owned(),
                original_name: channel.name.clone(),
            })
            .collect();

        // sort_by_cached_key: the key hits the storage, evaluate it once per channel
        items.sort_by_cached_key(|item| {
            let last_message_arrived_at = app
                .storage
                .last_message(item.channel_id)
                .map(|message| message.arrived_at);
            (Reverse(last_message_arrived_at), item.name.clone())
        });

        Self {
            items,
            ..Self::default()
        }
    }

    pub fn prev(&mut self) {
        let selected = self
            .state
            .selected()
            .map(|idx| idx.saturating_sub(1))
            .unwrap_or(0);
        self.state.select(Some(selected));
    }

    pub fn next(&mut self) {
        let selected = self.state.selected().map(|idx| idx + 1).unwrap_or(0);
        self.state.select(Some(selected));
    }

    fn filter_by_input(&mut self) {
        let query = self.input.data.to_lowercase();
        let index = self.items.iter().enumerate().filter_map(|(idx, item)| {
            if item.name.to_lowercase().contains(&query)
                || item.original_name.to_lowercase().contains(&query)
            {
                Some(idx)
            } else {
                None
            }
        });
        self.filtered_index.clear();
        self.filtered_index.extend(index);
    }

    pub fn filtered_names(&mut self) -> impl Iterator<Item = String> + '_ {
        self.filter_by_input();
        self.filtered_index
            .iter()
            .map(|&idx| self.items[idx].name.clone())
    }

    pub fn selected_channel_id(&self) -> Option<&ChannelId> {
        let idx = self.state.selected()?;
        let item_idx = self.filtered_index[idx];
        let item = &self.items[item_idx];
        Some(&item.channel_id)
    }
}
