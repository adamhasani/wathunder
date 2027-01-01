//! The worker side of the account status ("story") updates.
//!
//! Incoming posts are filed in the archive `statuses` table, with their own
//! protobuf so their media can be downloaded again. Pictures download into
//! the media cache on arrival, like any attachment; a video once the viewer
//! shows its post. Outgoing posts go through the
//! protocol library status API, to the audience the phone's privacy setting
//! names, and never to a wider one.

use super::*;

use crate::archive::STATUS_CHAT;
use crate::model::{
    STATUS_LIFE_SECS, StatusAudience, StatusAudienceList, StatusAudienceMode, StatusUpdate,
};

/// The file name a saved status gets: who posted it and when, so a folder
/// of them sorts and reads well.
fn status_file_name(status: &StatusUpdate, extension: &str) -> String {
    let who = status
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| status.sender.split('@').next().unwrap_or("status"));
    let who: String = who
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("status-{who}-{}.{extension}", status.timestamp)
}

/// A path in `folder` for `name` that nothing occupies yet, creating the
/// folder: saving the same status twice keeps both copies.
fn unique_status_path(folder: &std::path::Path, name: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let path = std::path::Path::new(name);
    let stem = path.file_stem().map_or_else(
        || name.to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    let extension = path
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    let mut number = 1usize;
    loop {
        let target = if number == 1 {
            folder.join(name)
        } else {
            folder.join(format!("{stem} ({number}){extension}"))
        };
        if !target.exists() {
            return Ok(target);
        }
        number += 1;
    }
}

/// Why a status has nobody to go to.
#[derive(Debug, PartialEq, Eq)]
enum NoAudience {
    /// The audience resolves to nobody, or its mode is unknown.
    Nobody,
    /// The deny list names a privacy id whose number this account does not
    /// know, so the saved contact it is cannot be left out.
    Unmatched,
}

/// What a status post downloads: its picture or its video.
enum StatusMedia {
    Image(wa::message::ImageMessage),
    Video(wa::message::VideoMessage),
}

impl StatusMedia {
    /// The post's picture or video, if it has one. A round video (PTV) is a
    /// video too, as the worker classifies it.
    fn of(base: &wa::Message) -> Option<Self> {
        if let Some(image) = base.image_message.as_option() {
            Some(Self::Image(image.clone()))
        } else {
            base.video_message
                .as_option()
                .or(base.ptv_message.as_option())
                .map(|video| Self::Video(video.clone()))
        }
    }

    fn downloadable(&self) -> &dyn Downloadable {
        match self {
            Self::Image(image) => image,
            Self::Video(video) => video,
        }
    }

    fn mime(&self) -> String {
        match self {
            Self::Image(image) => image.mimetype.clone(),
            Self::Video(video) => video.mimetype.clone(),
        }
        .unwrap_or_default()
    }

    /// A picture downloads on its own, under the automatic limit; a video
    /// only once the person opens the post, like a clip clicked in a chat.
    fn limit(&self) -> u64 {
        match self {
            Self::Image(_) => ATTACHMENT_DOWNLOAD_LIMIT,
            Self::Video(_) => u64::MAX,
        }
    }
}

/// The people a status goes to for one known audience mode: a restricted
/// audience that names no member is never widened to everyone. `canonical`
/// names a person as this account files them, so a privacy id and a phone
/// number compare equal.
fn status_audience(
    mode: wa::sync_action_value::status_privacy_action::StatusDistributionMode,
    saved: &[Jid],
    allowed: &[Jid],
    selected: &[Jid],
    canonical: impl Fn(&Jid) -> String,
) -> Result<Vec<Jid>, NoAudience> {
    use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
    let mut recipients = match mode {
        Mode::CONTACTS => saved.to_vec(),
        Mode::ALLOW_LIST => allowed.to_vec(),
        Mode::DENY_LIST => {
            if allowed
                .iter()
                .any(|jid| jid.is_lid() && canonical(jid).ends_with("@lid"))
            {
                return Err(NoAudience::Unmatched);
            }
            let excluded: Vec<String> = allowed.iter().map(&canonical).collect();
            saved
                .iter()
                .filter(|jid| !excluded.contains(&canonical(jid)))
                .cloned()
                .collect()
        }
        Mode::CLOSE_FRIENDS | Mode::CUSTOM_LIST => selected.to_vec(),
        _ => return Err(NoAudience::Nobody),
    };
    recipients.sort_by_key(|jid| canonical(jid));
    recipients.dedup_by(|left, right| canonical(left) == canonical(right));
    if recipients.is_empty() {
        Err(NoAudience::Nobody)
    } else {
        Ok(recipients)
    }
}

impl Worker {
    /// Reads the live statuses from the archive and hands them to the
    /// Updates page. Statuses older than their 24 hours are forgotten first.
    pub(super) fn emit_statuses(&mut self) {
        // Posts filed before their sender was recognised as us (our LID, or
        // the bare status@broadcast a history post with no participant
        // carries) become our own again, so "My status" is not missing
        // while contacts show.
        let _ = self.archive.repair_own_statuses(
            &self.me(),
            self.me_pn.as_deref(),
            self.me_lid.as_deref(),
        );
        let before = crate::util::now() - STATUS_LIFE_SECS;
        if let Err(error) = self.archive.prune_statuses(before) {
            log::warn!("could not prune old statuses: {error}");
        }
        let statuses = self.archive.statuses().unwrap_or_default();
        self.emit(Event::Statuses(statuses));
    }

    /// The synced status audience in the window's terms, when it has
    /// reached this device.
    fn status_audience_model(&self) -> Option<StatusAudience> {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        let audience = self.client.as_ref()?.status().audience()?;
        let mode = match audience.mode.and_then(|mode| mode.as_known())? {
            Mode::CONTACTS => StatusAudienceMode::Contacts,
            Mode::DENY_LIST => StatusAudienceMode::Except,
            Mode::ALLOW_LIST => StatusAudienceMode::OnlyShare,
            Mode::CLOSE_FRIENDS => StatusAudienceMode::CloseFriends,
            Mode::CUSTOM_LIST => StatusAudienceMode::CustomList,
            _ => return None,
        };
        let people = |ids: &[String]| {
            ids.iter()
                .filter_map(|id| id.parse::<Jid>().ok())
                .filter(|jid| jid.is_pn() || jid.is_lid())
                .map(|jid| self.canonical(&jid))
                .collect::<Vec<_>>()
        };
        Some(StatusAudience {
            mode,
            user_jids: people(&audience.user_jid),
            lists: audience
                .custom_lists
                .iter()
                .map(|list| StatusAudienceList {
                    id: list.list_id.clone().unwrap_or_default(),
                    name: list.name.clone().unwrap_or_default(),
                    emoji: list.emoji.clone(),
                    members: people(&list.user_jid),
                    selected: list.is_selected == Some(true),
                })
                .collect(),
        })
    }

    pub(super) fn emit_status_audience(&self) {
        self.emit(Event::StatusAudience(self.status_audience_model()));
    }

    /// Saves a new status audience and syncs it to the phone through the
    /// `status_privacy` app-state action, starting from the synced value
    /// so share flags and lists the picker did not touch survive.
    pub(super) fn set_status_audience(&mut self, wanted: StatusAudience) {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        let Some(client) = self.client.clone() else {
            self.emit(Event::Error(
                crate::i18n::gettext(self.locale, "Not connected to WhatsApp").into_owned(),
            ));
            self.emit_status_audience();
            return;
        };
        let current = client.status().audience();
        let mut action = current.as_deref().cloned().unwrap_or_default();
        action.mode = Some(
            match wanted.mode {
                StatusAudienceMode::Contacts => Mode::CONTACTS,
                StatusAudienceMode::Except => Mode::DENY_LIST,
                StatusAudienceMode::OnlyShare => Mode::ALLOW_LIST,
                StatusAudienceMode::CloseFriends => Mode::CLOSE_FRIENDS,
                StatusAudienceMode::CustomList => Mode::CUSTOM_LIST,
            }
            .into(),
        );
        action.user_jid = wanted.user_jids.clone();
        // Lists the picker carried replace their synced selves; a list it
        // never saw (made on the phone since) is kept, never deleted.
        for list in &wanted.lists {
            let mut entry = wa::sync_action_value::status_privacy_action::CustomList::default();
            entry.list_id = Some(list.id.clone());
            entry.name = (!list.name.is_empty()).then(|| list.name.clone());
            entry.emoji = list.emoji.clone();
            entry.is_selected = Some(list.selected);
            entry.user_jid = list.members.clone();
            match action
                .custom_lists
                .iter_mut()
                .find(|known| known.list_id.as_deref() == Some(list.id.as_str()))
            {
                Some(known) => *known = entry,
                None => action.custom_lists.push(entry),
            }
        }
        if action.modes.is_empty() {
            action.modes = vec![action.mode.unwrap()];
        }
        let mut value = wa::SyncActionValue::default();
        value.status_privacy = MessageField::some(action);
        value.timestamp = Some(jiff::Timestamp::now().as_millisecond());
        let session = self.account_session;
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let result = client
                .send_app_state_action(&whatsapp_rust::schemas::STATUS_PRIVACY, &[], &value)
                .await
                .map(|()| wanted)
                .map_err(|error| error.to_string());
            let _ = commands.send(Command::StatusAudienceSynced { session, result });
        });
    }

    pub(super) fn status_audience_synced(&mut self, result: Result<StatusAudience, String>) {
        match result {
            Ok(audience) => {
                log::info!("status audience synced to the phone");
                self.emit(Event::StatusAudience(Some(audience)));
            }
            Err(error) => {
                log::warn!("status audience not synced: {error}");
                self.emit(Event::Error(
                    crate::i18n::gettext(self.locale, "Could not save who can see your status")
                        .into_owned(),
                ));
                self.emit_status_audience();
            }
        }
    }

    /// Asks the phone for the current status feed on every connection.
    /// The INITIAL_STATUS_V3 chunk is not resent on every reconnect, and a
    /// post made on the phone while this device was away (our own
    /// included) otherwise never reaches Updates. The answer arrives as a
    /// history chunk carrying the feed in `status_v3_messages` or as the
    /// status@broadcast conversation; `parse_history` and `file_history`
    /// file either shape like the initial feed.
    pub(super) fn request_status_feed(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Ok(jid) = "status@broadcast".parse::<Jid>() else {
            return;
        };
        tokio::spawn(async move {
            match client
                .fetch_message_history(&jid, "", false, crate::util::now(), 100)
                .await
            {
                Ok(_) => log::info!("asked the phone for the current status feed"),
                Err(error) => log::warn!("could not ask for the status feed: {error}"),
            }
        });
    }

    /// Files the status posts a history chunk carries. WhatsApp sends the
    /// current feed in the INITIAL_STATUS_V3 chunk's `status_v3_messages`
    /// (wrapped as the status@broadcast conversation by `parse_history`);
    /// dropping it, as every other broadcast list is dropped, left Updates
    /// empty until a post arrived live. `revoked` names posts the same
    /// chunk took back: they are removed first, so a post and its revoke
    /// in one chunk cannot leave the post standing.
    pub(super) fn file_history_statuses(
        &mut self,
        messages: Vec<ParsedMessage>,
        revoked: &[String],
    ) {
        let mut filed = false;
        for target in revoked {
            if self.archive.remove_status(target).is_ok() {
                filed = true;
            }
        }
        for message in messages {
            if message.revoked_by_sender || self.archive.status_removed(&message.id).unwrap_or(true)
            {
                continue;
            }
            // Our own history post may carry no participant (the parser
            // then names status@broadcast) or our LID with from_me unset;
            // both are ours, never a contact named after the broadcast.
            let sender = if message.from_me {
                self.me()
            } else {
                match &message.sender {
                    Some(sender) if sender != STATUS_CHAT => self.canonical_str(sender),
                    _ => self.me(),
                }
            };
            let from_me = message.from_me || self.is_me(&sender);
            let decoded = wa::Message::decode(&mut message.raw.as_slice()).ok();
            let base = decoded.as_ref().map(|m| m.get_base_message());
            if base.is_some_and(|b| b.reaction_message.is_set() || b.enc_reaction_message.is_set())
            {
                continue;
            }
            let background = base
                .and_then(|b| b.extended_text_message.as_option())
                .and_then(|text| text.background_argb);
            let content = match message.content {
                Content::Text { text, .. } => Content::Text {
                    text,
                    preview: None,
                },
                other => other,
            };
            let already_downloaded = self
                .archive
                .status(&message.id)
                .ok()
                .flatten()
                .and_then(|stored| stored.content.media().and_then(|media| media.path.clone()))
                .is_some();
            let sender_name = message
                .push_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .or_else(|| self.name_for(&sender));
            let status = StatusUpdate {
                id: message.id.clone(),
                sender: sender.clone(),
                sender_name,
                timestamp: message.timestamp,
                from_me,
                content,
                background,
                viewed: from_me || message.status == Delivery::Read,
                download_failed: false,
                viewers: Vec::new(),
            };
            if let Err(error) = self.archive.put_status(&status) {
                log::warn!("could not store a history status update: {error}");
                continue;
            }
            let _ = self.archive.set_status_raw(&status.id, &message.raw);
            // Our own post made on the phone carries who has seen it in
            // its history receipts; without them "My status" shows the
            // post but never its viewers.
            if from_me {
                for receipt in &message.receipts {
                    // A zero is a time the phone does not have.
                    let Some(at) = receipt.read_timestamp.filter(|&at| at > 0) else {
                        continue;
                    };
                    let viewer = self.canonical_str(&receipt.user_jid);
                    if !self.is_me(&viewer) {
                        let _ = self.archive.record_status_viewer(&status.id, &viewer, at);
                    }
                }
            }
            filed = true;
            if !already_downloaded
                && let Some(image) = base.and_then(|b| b.image_message.as_option())
            {
                self.download_status_media(&status.id, &sender, StatusMedia::Image(image.clone()));
            }
        }
        if filed {
            log::info!("status feed filed from history");
            self.emit_statuses();
        }
    }

    /// Files one incoming (or phone-sent) status post.
    pub(super) fn ingest_status(&mut self, message: &Arc<wa::Message>, info: &MessageInfo) {
        // A post from our phone/emulator may arrive under our LID (in
        // sender or sender_alt) without is_from_me; recognise it as ours.
        let alt_is_me = info
            .source
            .sender_alt
            .as_ref()
            .is_some_and(|alt| self.is_me(&self.canonical(alt)));
        let sender = if info.source.is_from_me || alt_is_me {
            self.me()
        } else {
            self.canonical(&info.source.sender)
        };
        let from_me = info.source.is_from_me || self.is_me(&sender);
        let base = message.get_base_message();
        // A revoke takes the post back; a reaction is not part of the feed.
        if let Some(protocol) = base.protocol_message.as_option() {
            if protocol.r#type == Some(wa::message::protocol_message::Type::REVOKE)
                && let Some(target) = protocol.key.as_option().and_then(|key| key.id.clone())
            {
                let _ = self.archive.remove_status(&target);
                self.emit_statuses();
            }
            return;
        }
        if base.reaction_message.is_set()
            || base.enc_reaction_message.is_set()
            || self.archive.status_removed(&info.id).unwrap_or(true)
        {
            return;
        }
        let background = base
            .extended_text_message
            .as_option()
            .and_then(|text| text.background_argb);
        let Some(content) = classify(message) else {
            return;
        };
        // The feed shows text, pictures and clips; anything else WhatsApp
        // adds later is kept as its user-facing description.
        let content = match content {
            Content::Text { text, .. } => Content::Text {
                text,
                preview: None,
            },
            other => other,
        };
        // The picture already in the archive stays, however this copy came.
        let already_downloaded = self
            .archive
            .status(&info.id)
            .ok()
            .flatten()
            .and_then(|stored| stored.content.media().and_then(|media| media.path.clone()))
            .is_some();
        let sender_name = (!info.push_name.is_empty())
            .then(|| info.push_name.to_string())
            .or_else(|| self.name_for(&sender));
        let seen_elsewhere = self.early.take_read(STATUS_CHAT, &info.id).is_some();
        let status = StatusUpdate {
            id: info.id.to_string(),
            sender: sender.clone(),
            sender_name,
            timestamp: info.timestamp.as_secs(),
            from_me,
            content,
            background,
            viewed: from_me || seen_elsewhere,
            download_failed: false,
            viewers: Vec::new(),
        };
        if let Err(error) = self.archive.put_status(&status) {
            log::warn!("could not store a status update: {error}");
            return;
        }
        if let Err(error) = self
            .archive
            .set_status_raw(&status.id, &message.encode_to_vec())
        {
            log::warn!("could not store a status update's raw message: {error}");
        }
        // A status picture downloads like any attachment, into the cache. A
        // video waits until the viewer reaches it: clips are larger, and most
        // are never opened.
        if !already_downloaded && let Some(image) = base.image_message.as_option() {
            self.download_status_media(&status.id, &sender, StatusMedia::Image(image.clone()));
        }
        self.emit_statuses();
    }

    /// Downloads a status picture or video into the media cache, once at a
    /// time per status.
    fn download_status_media(&mut self, id: &str, sender: &str, media: StatusMedia) {
        if !self.status_downloads.insert(id.to_owned()) {
            return;
        }
        let Some(client) = self.client.clone() else {
            // Offline: the viewer offers Try again, as for a failed download.
            self.status_downloads.remove(id);
            let _ = self.archive.set_status_download_failed(id, true);
            self.emit_statuses();
            return;
        };
        let dir = self.dirs.media_cache_dir();
        let commands = self.commands.clone();
        let id = id.to_owned();
        let sender = sender.to_owned();
        let session = self.account_session;
        tokio::spawn(async move {
            let path = media_path(&dir, &sender, &id, &media.mime(), None);
            let result = with_attachment_deadline(
                attachment_deadline(media.downloadable().file_length()),
                download_attachment(&client, media.downloadable(), &dir, &path, media.limit()),
            )
            .await;
            let _ = commands.send(Command::StatusDownloaded {
                session,
                id,
                result,
            });
        });
    }

    /// Downloads a status's picture or video from the post's stored
    /// protobuf: a video once the viewer shows it, and either one again after
    /// a failed download or one the media cache has lost.
    pub(super) fn fetch_status_media(&mut self, id: String) {
        let Some(status) = self.archive.status(&id).ok().flatten() else {
            return;
        };
        let media = self
            .archive
            .status_raw(&id)
            .ok()
            .flatten()
            .and_then(|raw| wa::Message::decode_from_slice(&raw).ok())
            .and_then(|message| StatusMedia::of(message.get_base_message()));
        let Some(media) = media else {
            // A post whose media cannot be read now offers Try again rather
            // than waiting on a download that never started.
            let _ = self.archive.set_status_download_failed(&id, true);
            self.emit_statuses();
            return;
        };
        let sender = status.sender.clone();
        self.download_status_media(&id, &sender, media);
    }

    /// Saves a status post into the download folder: its picture or video
    /// file, or its text as a `.txt` file. Media that has not downloaded yet
    /// is fetched first and saved when it lands.
    pub(super) fn save_status(&mut self, id: String) {
        let Some(status) = self.archive.status(&id).ok().flatten() else {
            return;
        };
        match &status.content {
            Content::Text { text, .. } => {
                let name = status_file_name(&status, "txt");
                let folder = self.download_dir(&status.sender);
                let saved = unique_status_path(&folder, &name)
                    .and_then(|target| std::fs::write(&target, text).map(|()| target));
                self.report_status_saved(saved);
            }
            Content::Image { media, .. } | Content::Video { media, .. } => {
                match media.path.as_deref().filter(|path| path.is_file()) {
                    Some(path) => {
                        let extension = extension_for(&media.mime, None);
                        let name = status_file_name(&status, &extension);
                        let folder = self.download_dir(&status.sender);
                        let saved = save_album_copy(path, &folder, &name);
                        self.report_status_saved(saved);
                    }
                    None => {
                        // Fetch it through the usual path, then save on arrival.
                        self.status_saves_pending.insert(id.clone());
                        self.fetch_status_media(id);
                    }
                }
            }
            _ => {
                self.emit(Event::Error(
                    crate::i18n::gettext(self.locale, "This status cannot be saved").into_owned(),
                ));
            }
        }
    }

    fn report_status_saved(&self, saved: std::io::Result<PathBuf>) {
        let event = match saved {
            Ok(target) => Event::Info(
                crate::i18n::gettext(self.locale, "Saved {}").replacen(
                    "{}",
                    &target
                        .file_name()
                        .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
                    1,
                ),
            ),
            Err(error) => Event::Error(
                crate::i18n::gettext(self.locale, "Could not save the status: {error}")
                    .replace("{error}", &error.to_string()),
            ),
        };
        self.emit(event);
    }

    /// Files a downloaded status picture or video, or records that it failed.
    pub(super) fn status_downloaded(&mut self, id: String, result: Result<PathBuf, String>) {
        self.status_downloads.remove(&id);
        let save_when_done = self.status_saves_pending.remove(&id);
        match result {
            Ok(path) => {
                // A file the archive does not name is not downloaded: the viewer
                // would wait on it forever, so it offers Try again instead.
                let filed = self.archive.set_status_media_path(&id, &path).is_ok();
                let _ = self.archive.set_status_download_failed(&id, !filed);
                if save_when_done && filed {
                    self.save_status(id);
                }
            }
            Err(error) => {
                log::debug!("status media not downloaded: {error}");
                let _ = self.archive.set_status_download_failed(&id, true);
                if save_when_done {
                    self.emit(Event::Error(
                        crate::i18n::gettext(
                            self.locale,
                            "Could not download the status to save it",
                        )
                        .into_owned(),
                    ));
                }
            }
        }
        self.emit_statuses();
    }

    /// The saved contacts a status goes to, from the phone's audience
    /// setting, and the privacy setting that names that audience. A
    /// restricted audience that resolves to nobody is an error, never a
    /// reason to send to everyone.
    fn status_recipients(
        &self,
        client: &Client,
    ) -> Result<(Vec<Jid>, whatsapp_rust::StatusPrivacySetting), String> {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        use whatsapp_rust::StatusPrivacySetting;
        let locale = self.locale;
        let unsynced = || {
            crate::i18n::gettext(
                locale,
                "Your status audience has not reached this device yet",
            )
            .into_owned()
        };
        let none =
            || crate::i18n::gettext(locale, "No contacts to share the status with").into_owned();
        let Some(audience) = client.status().audience() else {
            return Err(unsynced());
        };
        // An unknown mode is not permission to use everyone.
        let Some(mode) = audience.mode.and_then(|mode| mode.as_known()) else {
            return Err(unsynced());
        };
        let user = |id: &str| {
            id.parse::<Jid>()
                .ok()
                .filter(|jid| jid.is_pn() || jid.is_lid())
        };
        let listed = |ids: &[String]| ids.iter().filter_map(|id| user(id)).collect::<Vec<_>>();
        let saved: Vec<Jid> = self
            .contacts
            .values()
            .filter(|contact| contact.saved)
            .filter_map(|contact| user(&contact.id))
            .collect();
        let selected = |lists: &[wa::sync_action_value::status_privacy_action::CustomList]| {
            lists
                .iter()
                .filter(|list| match mode {
                    // Close friends is its own list, never another selected one.
                    Mode::CLOSE_FRIENDS => list.list_id.as_deref() == Some("close_friends"),
                    _ => list.is_selected == Some(true),
                })
                .flat_map(|list| listed(&list.user_jid))
                .collect::<Vec<_>>()
        };
        let recipients = status_audience(
            mode,
            &saved,
            &listed(&audience.user_jid),
            &selected(&audience.custom_lists),
            |jid| self.canonical(jid),
        )
        .map_err(|reason| match reason {
            NoAudience::Nobody => none(),
            // A person the phone excludes by privacy id could still receive
            // the post, so it waits until their number is known.
            NoAudience::Unmatched => crate::i18n::gettext(
                locale,
                "Your status audience names someone this device does not know yet",
            )
            .into_owned(),
        })?;
        let privacy = match mode {
            Mode::CONTACTS => StatusPrivacySetting::Contacts,
            Mode::DENY_LIST => StatusPrivacySetting::DenyList,
            _ => StatusPrivacySetting::AllowList,
        };
        Ok((recipients, privacy))
    }

    /// The client and audience for a post, or the post's failure told to
    /// the window.
    fn status_send_target(
        &mut self,
        attempt: u64,
    ) -> Option<(Arc<Client>, Vec<Jid>, whatsapp_rust::StatusPrivacySetting)> {
        let target = match self.client.clone() {
            Some(client) => self
                .status_recipients(&client)
                .map(|(recipients, privacy)| (client, recipients, privacy)),
            None => {
                Err(crate::i18n::gettext(self.locale, "Not connected to WhatsApp").into_owned())
            }
        };
        match target {
            Ok(target) => Some(target),
            Err(error) => {
                self.emit(Event::StatusFailed { attempt, error });
                None
            }
        }
    }

    pub(super) fn send_status_text(&mut self, attempt: u64, text: String, background: u32) {
        let Some((client, recipients, privacy)) = self.status_send_target(attempt) else {
            return;
        };
        let options = whatsapp_rust::StatusSendOptions::default().with_privacy(privacy);
        let session = self.account_session;
        let commands = self.commands.clone();
        let text_for_file = text.clone();
        tokio::spawn(async move {
            let result = client
                .status()
                .send_text(
                    &text,
                    background,
                    wa::message::extended_text_message::FontType::SYSTEM,
                    &recipients,
                    options,
                )
                .await;
            let command = match result {
                Ok(sent) => Command::StatusPosted {
                    session,
                    attempt,
                    id: sent.message_id.to_string(),
                    content: Content::Text {
                        text: text_for_file,
                        preview: None,
                    },
                    background: Some(background),
                },
                Err(error) => Command::StatusFailed {
                    session,
                    attempt,
                    error: error.to_string(),
                },
            };
            let _ = commands.send(command);
        });
    }

    pub(super) fn send_status_image(
        &mut self,
        attempt: u64,
        path: PathBuf,
        caption: Option<String>,
    ) {
        let Some((client, recipients, privacy)) = self.status_send_target(attempt) else {
            return;
        };
        let options = whatsapp_rust::StatusSendOptions::default().with_privacy(privacy);
        let session = self.account_session;
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let send = async {
                let data = tokio::fs::read(&path)
                    .await
                    .map_err(|error| error.to_string())?;
                let picture = image::load_from_memory(&data).map_err(|error| error.to_string())?;
                let thumbnail = encode_jpeg(&picture.thumbnail(320, 320), 70)?;
                // The wire declares image/jpeg, so the upload is a JPEG
                // whatever the picked file was.
                let jpeg = encode_jpeg(&picture, 90)?;
                let (width, height) = (picture.width(), picture.height());
                let upload = client
                    .upload(jpeg, MediaType::Image, UploadOptions::default())
                    .await
                    .map_err(|error| error.to_string())?;
                let sent = client
                    .status()
                    .send_image(upload, thumbnail, caption.as_deref(), &recipients, options)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>((sent, width, height))
            }
            .await;
            let command = match send {
                Ok((sent, width, height)) => {
                    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                    Command::StatusPosted {
                        session,
                        attempt,
                        id: sent.message_id.to_string(),
                        content: Content::Image {
                            caption,
                            media: Media {
                                mime: "image/jpeg".to_owned(),
                                size,
                                width: Some(width),
                                height: Some(height),
                                album: None,
                                path: Some(path),
                                state: Default::default(),
                            },
                            motion: None,
                        },
                        background: None,
                    }
                }
                Err(error) => Command::StatusFailed {
                    session,
                    attempt,
                    error,
                },
            };
            let _ = commands.send(command);
        });
    }

    pub(super) fn send_status_video(
        &mut self,
        attempt: u64,
        path: PathBuf,
        caption: Option<String>,
    ) {
        let Some((client, recipients, privacy)) = self.status_send_target(attempt) else {
            return;
        };
        let options = whatsapp_rust::StatusSendOptions::default().with_privacy(privacy);
        let session = self.account_session;
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let send = async {
                let bytes = tokio::fs::read(&path)
                    .await
                    .map_err(|error| error.to_string())?;
                // Phones refuse a video whose index follows its media, and
                // only MP4 plays inline as a status.
                let bytes =
                    tokio::task::spawn_blocking(move || super::mp4_index::index_first(bytes))
                        .await
                        .map_err(|error| error.to_string())?;
                let poster = {
                    let bytes = bytes.clone();
                    tokio::task::spawn_blocking(move || crate::animation::poster(&bytes))
                        .await
                        .ok()
                        .flatten()
                };
                let thumbnail = poster
                    .as_ref()
                    .and_then(|poster| poster.picture.clone())
                    .and_then(|picture| {
                        super::thumbnail_jpeg(&image::DynamicImage::ImageRgb8(picture))
                    })
                    .unwrap_or_default();
                let seconds = poster.as_ref().map_or(0, |poster| poster.seconds);
                let size_in_pixels = poster.as_ref().map(|poster| (poster.width, poster.height));
                let upload = client
                    .upload(bytes, MediaType::Video, UploadOptions::default())
                    .await
                    .map_err(|error| error.to_string())?;
                let sent = client
                    .status()
                    .send_video(
                        upload,
                        thumbnail,
                        seconds,
                        caption.as_deref(),
                        &recipients,
                        options,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>((sent, seconds, size_in_pixels))
            }
            .await;
            let command = match send {
                Ok((sent, seconds, size_in_pixels)) => {
                    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                    Command::StatusPosted {
                        session,
                        attempt,
                        id: sent.message_id.to_string(),
                        content: Content::Video {
                            caption,
                            media: Media {
                                mime: "video/mp4".to_owned(),
                                size,
                                width: size_in_pixels.map(|(width, _)| width),
                                height: size_in_pixels.map(|(_, height)| height),
                                album: None,
                                path: Some(path),
                                state: Default::default(),
                            },
                            seconds: Some(seconds),
                            gif: false,
                            note: false,
                        },
                        background: None,
                    }
                }
                Err(error) => Command::StatusFailed {
                    session,
                    attempt,
                    error,
                },
            };
            let _ = commands.send(command);
        });
    }

    /// Files a status we posted, so it shows among our own updates.
    pub(super) fn status_posted(
        &mut self,
        attempt: u64,
        id: String,
        content: Content,
        background: Option<u32>,
    ) {
        let status = StatusUpdate {
            id,
            sender: self.me(),
            sender_name: self.me_name.clone(),
            timestamp: crate::util::now(),
            from_me: true,
            content,
            background,
            viewed: true,
            download_failed: false,
            viewers: Vec::new(),
        };
        if let Err(error) = self.archive.put_status(&status) {
            log::warn!("could not store our status update: {error}");
        }
        self.emit(Event::StatusPosted { attempt });
        self.emit_statuses();
    }

    /// Marks one status viewed here and, when read receipts are on and the
    /// account privacy allows them, tells WhatsApp so its poster sees it.
    pub(super) fn mark_status_viewed(&mut self, id: String, sender: String, receipts: bool) {
        let _ = self.archive.mark_status_viewed(&id);
        if let (Some(client), Ok(jid)) = (self.client.clone(), sender.parse::<Jid>()) {
            let commands = self.commands.clone();
            tokio::spawn(async move {
                let status = Jid::status_broadcast();
                if !receipts || !receipt_allowed(&client, &status, &commands, true).await {
                    return;
                }
                let ids = [id.as_str()];
                if let Err(error) = client.mark_as_read(&status, Some(&jid), &ids).await {
                    log::debug!("status read receipt not sent: {error}");
                }
            });
        }
        self.emit_statuses();
    }

    /// Marks statuses watched on another of our devices as viewed. One that
    /// has not arrived yet, as after being offline, is marked once it does.
    pub(super) fn statuses_seen_elsewhere<Id: AsRef<str>>(&mut self, ids: &[Id]) {
        let mut changed = false;
        for id in ids.iter().map(AsRef::as_ref) {
            match self.archive.status(id) {
                Ok(Some(status)) if !status.viewed => {
                    changed |= self.archive.mark_status_viewed(id).is_ok();
                }
                Ok(None) => self.early.wait_read(STATUS_CHAT, id, false),
                _ => {}
            }
        }
        if changed {
            self.emit_statuses();
        }
    }

    /// Replies to a status: a DM to its poster quoting the status, as the
    /// phone does (context names status@broadcast as the quoted chat).
    pub(super) fn reply_status(&mut self, id: String, sender: String, text: String) {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let (Some(client), Some(jid)) = (self.connected_client(), Self::jid_of(&sender)) else {
            self.emit(Event::Error(
                crate::i18n::gettext(self.locale, "Not connected to WhatsApp").into_owned(),
            ));
            return;
        };
        let status = self.archive.status(&id).ok().flatten();
        let quoted_proto = self
            .archive
            .status_raw(&id)
            .ok()
            .flatten()
            .and_then(|raw| wa::Message::decode_from_slice(&raw).ok())
            .unwrap_or_else(|| {
                wa::Message::text(
                    status
                        .as_ref()
                        .map(|status| status.content.summary())
                        .unwrap_or_default(),
                )
            });
        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some(id.clone());
        context.participant = Some(sender.clone());
        context.remote_jid = Some(STATUS_CHAT.to_owned());
        context.quoted_message = MessageField::some(quoted_proto);
        let message = wa::Message::text_with_context(text.clone(), context);
        let message_id = client.generate_message_id().into_string();
        let row = Message {
            id: message_id.clone(),
            chat: sender.clone(),
            sender: self.me(),
            sender_name: None,
            from_me: true,
            timestamp: crate::util::now(),
            content: Content::text(text),
            status: Delivery::Pending,
            delivered_at: None,
            read_at: None,
            quoted: Some(Quoted {
                chat: Some(STATUS_CHAT.to_owned()),
                id,
                sender: sender.clone(),
                sender_name: status
                    .as_ref()
                    .and_then(|status| status.sender_name.clone()),
                summary: status
                    .as_ref()
                    .map(|status| status.content.summary())
                    .unwrap_or_default(),
                labelled: None,
                mentions: Vec::new(),
            }),
            reactions: Vec::new(),
            history_order: None,
            edited: false,
            mentions: Vec::new(),
            forwarded: false,
            revoked_by_sender: false,
            thumbnail: None,
        };
        self.store_message(row, Some(message.encode_to_vec()), None);
        tokio::spawn(send_outgoing(
            client,
            self.commands.clone(),
            None,
            sender,
            jid,
            message_id,
            message,
            None,
            None,
        ));
    }

    /// Reacts to a status with an emoji: a reaction DM to its poster whose
    /// key names status@broadcast, as the phone sends it.
    pub(super) fn react_status(&mut self, id: String, sender: String, emoji: String) {
        let (Some(client), Some(jid)) = (self.client.clone(), Self::jid_of(&sender)) else {
            self.emit(Event::Error(
                crate::i18n::gettext(self.locale, "Not connected to WhatsApp").into_owned(),
            ));
            return;
        };
        let mut key = wa::MessageKey::default();
        key.remote_jid = Some(STATUS_CHAT.to_owned());
        key.from_me = Some(false);
        key.id = Some(id);
        key.participant = Some(sender);
        tokio::spawn(async move {
            if let Err(error) = client.send_reaction_raw(jid, key, &emoji).await {
                log::warn!("could not react to a status: {error}");
            }
        });
    }

    /// Picks a picture for a status post with the desktop picker.
    pub(super) fn pick_status_image(&self, token: u64) {
        let events = self.events.clone();
        let waker = self.waker.clone();
        let locale = self.locale;
        tokio::task::spawn_blocking(move || {
            let path = rfd::FileDialog::new()
                .set_title(crate::i18n::gettext(
                    locale,
                    "Choose a picture or video for your status",
                ))
                .add_filter(
                    crate::i18n::gettext(locale, "Images and videos"),
                    &["jpg", "jpeg", "png", "webp", "gif", "mp4"],
                )
                .pick_file();
            let _ = events.send(Event::StatusImagePicked { token, path });
            waker.wake();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A post's picture downloads under the automatic limit and its video
    /// as one the person asked for; a text post has nothing to download.
    #[test]
    fn a_status_downloads_its_picture_or_video() {
        let mut image = wa::message::ImageMessage::default();
        image.mimetype = Some("image/jpeg".into());
        let mut picture = wa::Message::default();
        picture.image_message = MessageField::some(image);
        let media = StatusMedia::of(&picture).expect("a picture");
        assert_eq!(media.mime(), "image/jpeg");
        assert_eq!(media.limit(), ATTACHMENT_DOWNLOAD_LIMIT);

        let mut clip = wa::message::VideoMessage::default();
        clip.mimetype = Some("video/mp4".into());
        let mut video = wa::Message::default();
        video.video_message = MessageField::some(clip);
        let media = StatusMedia::of(&video).expect("a video");
        assert_eq!(media.mime(), "video/mp4");
        assert_eq!(media.limit(), u64::MAX);

        // A round video is classified as a video, so it downloads as one.
        let mut round = wa::message::VideoMessage::default();
        round.mimetype = Some("video/mp4".into());
        let mut note = wa::Message::default();
        note.ptv_message = MessageField::some(round);
        let media = StatusMedia::of(&note).expect("a round video");
        assert!(matches!(media, StatusMedia::Video(_)));

        assert!(StatusMedia::of(&wa::Message::default()).is_none());
    }

    /// A post whose stored protobuf cannot be read offers Try again, instead
    /// of leaving the viewer on a download that never started.
    #[test]
    fn a_status_whose_media_cannot_be_read_offers_try_again() {
        let (mut worker, events, _commands, _wa) = super::super::receipt_tests::worker();
        let status = StatusUpdate {
            id: "status-video".into(),
            sender: "1@s.whatsapp.net".into(),
            sender_name: None,
            timestamp: crate::util::now(),
            from_me: false,
            content: crate::model::Content::Video {
                caption: None,
                media: crate::model::Media {
                    mime: "video/mp4".into(),
                    size: 10,
                    width: None,
                    height: None,
                    album: None,
                    path: None,
                    state: Default::default(),
                },
                seconds: Some(4),
                gif: false,
                note: false,
            },
            background: None,
            viewed: false,
            download_failed: false,
            viewers: Vec::new(),
        };
        // Filed without its protobuf, so there is nothing to download from.
        worker.archive.put_status(&status).expect("stored");
        worker.fetch_status_media("status-video".into());
        let stored = worker
            .archive
            .status("status-video")
            .expect("read")
            .expect("there");
        assert!(stored.download_failed, "the viewer offers Try again");
        let told = events.try_iter().any(|event| {
            matches!(&event, Event::Statuses(statuses)
                if statuses.iter().any(|status| status.id == "status-video" && status.download_failed))
        });
        assert!(told, "the window hears it");
        assert!(worker.status_downloads.is_empty(), "nothing is in flight");
    }

    /// A status watched on the phone is no longer new here (#1617), whether
    /// the phone's receipt comes after the status or, after being offline,
    /// before it.
    #[test]
    fn a_status_watched_on_the_phone_is_viewed_here() {
        let (mut worker, events, _commands, _wa) = super::super::receipt_tests::worker();
        let mut message = wa::Message::default();
        message.conversation = Some("A status".into());
        let message = Arc::new(message);
        let info = |id: &str| {
            let mut info = MessageInfo {
                id: id.into(),
                timestamp: whatsapp_rust::wacore::time::from_secs(crate::util::now()).unwrap(),
                ..Default::default()
            };
            info.source.chat = Jid::status_broadcast();
            info.source.sender = jid(super::super::receipt_tests::PEER);
            info
        };
        let seen =
            |id: &str, kind| super::super::receipt_tests::receipt("status@broadcast", &[id], kind);
        let viewed = |worker: &Worker, id: &str| worker.archive.status(id).unwrap().unwrap().viewed;

        worker.ingest_status(&message, &info("after"));
        worker.ingest_status(&message, &info("unseen"));
        assert!(!viewed(&worker, "after"));
        while events.try_recv().is_ok() {}
        worker.on_receipt(&seen("after", ReceiptType::ReadSelf));
        assert!(viewed(&worker, "after"));
        assert!(
            events.try_iter().any(|event| matches!(&event,
                Event::Statuses(all) if all.iter().any(|one| one.id == "after" && one.viewed))),
            "the Updates page hears it"
        );

        worker.on_receipt(&seen("before", ReceiptType::ReadSelf));
        worker.ingest_status(&message, &info("before"));
        assert!(viewed(&worker, "before"));

        // Someone else watching a status says nothing about ours.
        worker.on_receipt(&seen("unseen", ReceiptType::Read));
        assert!(!viewed(&worker, "unseen"));
    }

    fn jid(id: &str) -> Jid {
        id.parse().expect("a jid")
    }

    #[test]
    fn a_restricted_audience_never_widens_to_everyone() {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        let saved = [
            jid("15550000001@s.whatsapp.net"),
            jid("15550000002@s.whatsapp.net"),
        ];
        let same = |jid: &Jid| jid.user.to_string();
        // A restricted list that selects nobody is nobody, not everyone.
        for mode in [Mode::CLOSE_FRIENDS, Mode::CUSTOM_LIST] {
            assert_eq!(
                status_audience(mode, &saved, &[], &[], same),
                Err(NoAudience::Nobody)
            );
        }
        // An allow list with no entry is nobody either.
        assert_eq!(
            status_audience(Mode::ALLOW_LIST, &saved, &[], &[], same),
            Err(NoAudience::Nobody)
        );
        // Contacts with nothing saved is nobody.
        assert_eq!(
            status_audience(Mode::CONTACTS, &[], &[], &[], same),
            Err(NoAudience::Nobody)
        );
        // A selected list keeps exactly its members.
        let selected = [jid("15550000003@s.whatsapp.net")];
        assert_eq!(
            status_audience(Mode::CUSTOM_LIST, &saved, &[], &selected, same).unwrap(),
            selected
        );
    }

    #[test]
    fn a_deny_list_excludes_by_canonical_identity() {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        let saved = [
            jid("15550000001@s.whatsapp.net"),
            jid("15550000002@s.whatsapp.net"),
        ];
        // The excluded entry is the privacy id of the second saved contact.
        let excluded = [jid("42@lid")];
        let canonical = |jid: &Jid| match jid.user.as_str() {
            "42" => "15550000002".to_owned(),
            user => user.to_owned(),
        };
        let recipients =
            status_audience(Mode::DENY_LIST, &saved, &excluded, &[], canonical).unwrap();
        assert_eq!(recipients, [jid("15550000001@s.whatsapp.net")]);
    }

    /// A deny list naming a privacy id with no known number refuses the
    /// post: the saved contact it is could otherwise receive it.
    #[test]
    fn a_deny_list_with_an_unknown_privacy_id_refuses() {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        let saved = [jid("15550000002@s.whatsapp.net")];
        let excluded = [jid("42@lid")];
        let unmapped = |jid: &Jid| jid.to_string();
        assert_eq!(
            status_audience(Mode::DENY_LIST, &saved, &excluded, &[], unmapped),
            Err(NoAudience::Unmatched)
        );
    }
}
