//! Profile-picture sync, as WhatsApp Web does it.
//!
//! A cached picture used to be trusted for a day and only a live
//! `PictureUpdate` notice replaced it, so a photo changed on the phone or
//! in WhatsApp Web while WAThunder was away (or a notice the server never
//! sent this companion) left the old picture up. On each connection the
//! recent direct chats and our own account are asked for their current
//! picture id through USync (`get_user_info`, the same query WhatsApp Web
//! runs); an id that differs from the one last filed forces a fresh
//! lookup, and an id that vanished removes the picture. Names follow
//! their own channels: saved contacts and our own push name arrive by
//! app-state, a bot's name by its profile (asked on each connection).

use super::*;

/// How many recent direct chats one connection re-checks. The list the
/// reader sees is the recent one; older chats re-check when opened.
const PROFILE_SYNC_CHATS: usize = 40;

impl Worker {
    /// Asks the server for the current picture ids of our own account and
    /// the recent direct chats, and forces our own and the bots' pictures
    /// fresh (a bot's picture has no id to compare).
    pub(super) fn sync_profiles(&mut self) {
        if !matches!(self.status, LinkStatus::Connected) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let mut ids: Vec<String> = Vec::new();
        if let Some(me) = self.me_pn.clone() {
            ids.push(me);
        }
        if let Ok(chats) = self.archive.chats() {
            for chat in chats {
                if ids.len() >= PROFILE_SYNC_CHATS {
                    break;
                }
                if chat.archived || crate::model::is_bot(&chat.id) {
                    if crate::model::is_bot(&chat.id) {
                        self.fetch_avatar(chat.id.clone(), false, true);
                    }
                    continue;
                }
                if ChatKind::from_id(&chat.id) == ChatKind::Direct && !self.is_me(&chat.id) {
                    ids.push(chat.id);
                }
            }
        }
        let jids: Vec<Jid> = ids.iter().filter_map(|id| Self::jid_of(id)).collect();
        if jids.is_empty() {
            return;
        }
        let commands = self.commands.clone();
        let session = self.account_session;
        tokio::spawn(async move {
            match client.contacts().get_user_info(&jids).await {
                Ok(info) => {
                    let pictures = ids
                        .iter()
                        .filter_map(|id| {
                            let jid = Self::jid_of(id)?;
                            let info = info.get(&jid)?;
                            Some((
                                id.clone(),
                                info.picture_id.clone(),
                                info.picture_error.is_some(),
                            ))
                        })
                        .collect();
                    let _ = commands.send(Command::ProfilePictures { session, pictures });
                }
                Err(error) => log::debug!("profile pictures not synced: {error}"),
            }
        });
    }

    /// Files the picture ids the server just named: a changed id fetches
    /// the new picture at once, a vanished one removes it, an errored
    /// answer says nothing and keeps what is shown.
    pub(super) fn profile_pictures(
        &mut self,
        session: u64,
        pictures: Vec<(String, Option<String>, bool)>,
    ) {
        if session != self.account_session {
            return;
        }
        let mut changed = 0;
        for (id, picture_id, errored) in pictures {
            if errored {
                continue;
            }
            let key = format!("picture_id:{id}");
            let filed = self.archive.meta(&key).ok().flatten();
            if filed.as_deref() == picture_id.as_deref() {
                continue;
            }
            let _ = self
                .archive
                .set_meta(&key, picture_id.as_deref().unwrap_or(""));
            changed += 1;
            match picture_id {
                Some(_) => {
                    self.fetch_avatar(id.clone(), false, true);
                    self.fetch_avatar(id, true, true);
                }
                None if filed.is_some_and(|filed| !filed.is_empty()) => {
                    self.refresh_avatar(id, true);
                }
                None => {}
            }
        }
        if changed > 0 {
            log::info!("profile sync: {changed} picture(s) changed on the server");
        }
    }

    /// Subscribes to presence (online, last seen, and chatstate typing)
    /// for the recent chats, as WhatsApp Web does for its visible list:
    /// chatstate only reaches a companion that subscribed, so typing in
    /// a chat that was never opened here never showed in the list.
    pub(super) fn subscribe_recent_presence(&mut self) {
        let Ok(chats) = self.archive.chats() else {
            return;
        };
        let mut asked = 0;
        for chat in chats {
            if asked >= PROFILE_SYNC_CHATS {
                break;
            }
            if chat.archived || chat.left || self.is_me(&chat.id) {
                continue;
            }
            if ChatKind::from_id(&chat.id) == ChatKind::Broadcast {
                continue;
            }
            asked += 1;
            self.subscribe_presence(chat.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture id that changed on the server is filed and its picture
    /// asked for again; the same id asks nothing, an errored answer
    /// changes nothing, and a vanished id removes the picture.
    #[tokio::test]
    async fn profile_sync_follows_the_servers_picture_ids() {
        let (mut worker, events, _inbox, _wa) = super::super::receipt_tests::worker();
        let peer = "15551234567@s.whatsapp.net";
        worker.ensure_chat(peer, None);
        let session = worker.account_session;
        let drain = |events: &std::sync::mpsc::Receiver<crate::backend::Event>| {
            let mut avatars = 0;
            while let Ok(event) = events.try_recv() {
                if matches!(event, crate::backend::Event::Avatar { .. }) {
                    avatars += 1;
                }
            }
            avatars
        };
        drain(&events);

        // First sync names an id: filed, and a lookup is queued (the
        // worker is not connected, so it waits as pending).
        worker.profile_pictures(session, vec![(peer.into(), Some("p1".into()), false)]);
        assert_eq!(
            worker.archive.meta(&format!("picture_id:{peer}")).unwrap(),
            Some("p1".into())
        );
        assert!(worker.pending_avatars.contains_key(&(peer.into(), false)));

        // The same id again: nothing new is queued.
        worker.pending_avatars.clear();
        worker.profile_pictures(session, vec![(peer.into(), Some("p1".into()), false)]);
        assert!(worker.pending_avatars.is_empty());

        // An errored answer keeps the filed id.
        worker.profile_pictures(session, vec![(peer.into(), None, true)]);
        assert_eq!(
            worker.archive.meta(&format!("picture_id:{peer}")).unwrap(),
            Some("p1".into())
        );

        // The picture was removed on the phone: the cached copy goes and
        // the interface is told there is none.
        let cached = worker.avatar_file(peer, false);
        if let Some(parent) = cached.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&cached, b"old").unwrap();
        drain(&events);
        worker.profile_pictures(session, vec![(peer.into(), None, false)]);
        assert!(!cached.exists());
        assert!(drain(&events) > 0);

        // Another account's answer is ignored.
        worker.profile_pictures(session + 1, vec![(peer.into(), Some("p2".into()), false)]);
        assert_eq!(
            worker.archive.meta(&format!("picture_id:{peer}")).unwrap(),
            Some(String::new())
        );
    }
}
