//! Paging a channel's posts backwards from the server.
//!
//! A channel's history does not come from the phone: the server holds it,
//! and `newsletter().get_messages` pages it by the server id of the oldest
//! post held. The recent page fetched on connecting seeds that cursor (the
//! archive keeps each post's server id); scrolling to the top of a channel
//! whose archive is exhausted asks for the page before it.

use std::collections::HashMap;

use crate::model::ChatId;

/// Posts asked for in one page, on connecting and scrolling alike.
pub(super) const CHANNEL_BATCH: u32 = 50;

/// One post as the worker files it: id, time, whether it is ours, its
/// server id, and its body.
pub(super) type Post = (
    String,
    i64,
    bool,
    u64,
    whatsapp_rust::waproto::whatsapp::Message,
);

/// A page as the server sent it: the posts that can be filed, how many it
/// sent in all, and the oldest server id among them. A revoked post keeps
/// its envelope and loses its body, and a post may arrive without an id;
/// neither files, but both still count toward the page and its cursor.
pub(super) fn page(
    posts: Vec<whatsapp_rust::NewsletterMessage>,
) -> (Vec<Post>, usize, Option<u64>) {
    let fetched = posts.len();
    let oldest_server_id = posts.iter().map(|post| post.server_id).min();
    let messages = posts
        .into_iter()
        .filter_map(|post| {
            Some((
                post.message_id?.to_string(),
                post.timestamp as i64,
                post.is_sender,
                post.server_id,
                post.message?,
            ))
        })
        .collect();
    (messages, fetched, oldest_server_id)
}

/// Which channels have an older page in flight, and the oldest server id
/// seen for each this session. The remembered cursor covers posts the
/// archive cannot: a revoked post files no row, and a post deleted here
/// must not be asked for again on every scroll, so the cursor walks past
/// both for as long as the worker runs.
#[derive(Default)]
pub(super) struct State {
    /// The cursor each in-flight page was asked before.
    in_flight: HashMap<ChatId, Option<u64>>,
    cursor: HashMap<ChatId, u64>,
}

impl State {
    /// Starts an older page for `chat`, returning the cursor to ask before:
    /// the oldest server id the archive holds, or an older one remembered
    /// from a page whose posts could not all be filed. `None` when a page
    /// is already in flight; `Some(None)` asks for the newest page, for a
    /// channel nothing is held of yet.
    pub(super) fn begin(
        &mut self,
        chat: &ChatId,
        archived_oldest: Option<u64>,
    ) -> Option<Option<u64>> {
        if self.in_flight.contains_key(chat) {
            return None;
        }
        let before = match (archived_oldest, self.cursor.get(chat).copied()) {
            (Some(archived), Some(remembered)) => Some(archived.min(remembered)),
            (archived, remembered) => archived.or(remembered),
        };
        self.begin_before(chat, before)
    }

    /// Starts a page asked before exactly `before`, for reloading the
    /// posts above one chosen post rather than above the oldest held.
    /// `None` when a page is already in flight.
    pub(super) fn begin_before(
        &mut self,
        chat: &ChatId,
        before: Option<u64>,
    ) -> Option<Option<u64>> {
        if self.in_flight.contains_key(chat) {
            return None;
        }
        self.in_flight.insert(chat.clone(), before);
        Some(before)
    }

    /// Remembers the oldest server id a page carried, filed or not.
    pub(super) fn note(&mut self, chat: &ChatId, oldest_server_id: Option<u64>) {
        if let Some(oldest) = oldest_server_id {
            let cursor = self.cursor.entry(chat.clone()).or_insert(oldest);
            *cursor = (*cursor).min(oldest);
        }
    }

    /// Ends the in-flight page and says whether another may help: the
    /// server sent a full page, and it reached older than the cursor it
    /// was asked before. A short page is the channel's start, and a page
    /// that made no progress would be sent again on the next scroll.
    pub(super) fn finish(
        &mut self,
        chat: &ChatId,
        fetched: usize,
        oldest_server_id: Option<u64>,
    ) -> bool {
        let before = self.in_flight.remove(chat).flatten();
        self.note(chat, oldest_server_id);
        fetched >= CHANNEL_BATCH as usize
            && oldest_server_id.is_some_and(|oldest| before.is_none_or(|before| oldest < before))
    }

    /// Ends the in-flight page unanswered; the next scroll may ask again.
    pub(super) fn fail(&mut self, chat: &ChatId) {
        self.in_flight.remove(chat);
    }

    /// A new account starts over: no page in flight, no cursor remembered.
    pub(super) fn reset_session(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "1@newsletter";

    fn chat() -> ChatId {
        CHANNEL.to_owned()
    }

    #[test]
    fn a_page_is_asked_before_the_oldest_post_held() {
        let mut state = State::default();
        assert_eq!(state.begin(&chat(), Some(101)), Some(Some(101)));
        assert_eq!(
            state.begin(&chat(), Some(101)),
            None,
            "one page at a time per channel"
        );
        assert!(state.finish(&chat(), 50, Some(52)), "a full page: more");
        assert_eq!(
            state.begin(&chat(), Some(101)),
            Some(Some(52)),
            "the remembered cursor wins over the archive's when it is older"
        );
    }

    #[test]
    fn a_short_page_is_the_start_of_the_channel() {
        let mut state = State::default();
        assert_eq!(state.begin(&chat(), Some(30)), Some(Some(30)));
        assert!(!state.finish(&chat(), 29, Some(1)));
        assert_eq!(state.begin(&chat(), Some(30)), Some(Some(1)));
        assert!(!state.finish(&chat(), 0, None), "an empty page ends it");
    }

    #[test]
    fn a_page_that_makes_no_progress_ends_the_asking() {
        let mut state = State::default();
        assert_eq!(state.begin(&chat(), Some(52)), Some(Some(52)));
        // Every post in the page was already held or could not be filed,
        // so the oldest the server sent is the cursor itself.
        assert!(!state.finish(&chat(), 50, Some(52)));
    }

    #[test]
    fn a_channel_with_nothing_held_asks_for_its_newest_page() {
        let mut state = State::default();
        assert_eq!(state.begin(&chat(), None), Some(None));
        assert!(state.finish(&chat(), 50, Some(900)));
        assert_eq!(state.begin(&chat(), None), Some(Some(900)));
        state.fail(&chat());
        assert_eq!(
            state.begin(&chat(), None),
            Some(Some(900)),
            "a failed page may be asked again"
        );
    }

    #[test]
    fn the_recent_page_seeds_the_cursor_without_a_page_in_flight() {
        let mut state = State::default();
        state.note(&chat(), Some(500));
        assert_eq!(state.begin(&chat(), None), Some(Some(500)));
        state.reset_session();
        assert_eq!(state.begin(&chat(), None), Some(None));
    }
}
