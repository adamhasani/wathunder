//! The Updates page: the account's status ("story") updates, newest first,
//! and the viewer and composer beside them.
//!
//! Statuses live for 24 hours. The worker files them in the archive and the
//! page reads one list per poster: a ring marks a poster with something new,
//! and opening one marks their posts viewed here and on WhatsApp.

use egui::{
    Align, Color32, CornerRadius, Frame, Key, Layout, Margin, Rect, RichText, Sense, Stroke,
    Vec2, pos2, vec2,
};

use crate::app::App;
use crate::bidi::{PainterExt as _, ResponseExt as _, TextEditExt as _};
use crate::i18n::{Locale, gettext};
use crate::model::{
    Action, ChatId, Content, STATUS_LIFE_SECS, StatusAudience, StatusAudienceList,
    StatusAudienceMode, StatusUpdate,
};
use crate::theme::{self, Icon, Palette};
use crate::ui::widgets;

/// Whether a picked status file is a video. Only MP4 plays inline as a
/// status on phones, so it is the one video kind the picker offers.
pub fn is_status_video(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
}

/// The backgrounds a text status can be posted on, as 0xAARRGGBB.
pub const BACKGROUNDS: [u32; 6] = [
    0xFF1E6E4F, 0xFF1F3A5F, 0xFF5B2A6E, 0xFF7A2E1D, 0xFF2E4A2E, 0xFF3A3A3A,
];

/// The name of a background, in the reader's language, for the swatches'
/// accessible names. Each name is its own literal, so extraction finds it.
fn background_name(locale: Locale, background: u32) -> std::borrow::Cow<'static, str> {
    match BACKGROUNDS.iter().position(|known| *known == background) {
        Some(0) => gettext(locale, "Green"),
        Some(1) => gettext(locale, "Blue"),
        Some(2) => gettext(locale, "Purple"),
        Some(3) => gettext(locale, "Red"),
        Some(4) => gettext(locale, "Olive"),
        Some(5) => gettext(locale, "Gray"),
        _ => gettext(locale, "Color"),
    }
}

/// A background as a colour.
fn background_color(background: u32) -> Color32 {
    let [alpha, red, green, blue] = background.to_be_bytes();
    Color32::from_rgba_unmultiplied(red, green, blue, alpha)
}

/// The room around a pane's contents, the same on every side.
const PAD: f32 = 20.0;
/// The gap between a pane's parts.
const GAP: f32 = 12.0;
/// The height of the composer's row of controls under its card.
const CONTROLS: f32 = 36.0;
/// A post's card's corners.
const CARD_RADIUS: u8 = 10;

/// Asks for a repaint when the next status reaches its 24 hours, so an open
/// Updates page drops it without waiting for another event.
fn schedule_expiry(ctx: &egui::Context, statuses: &[StatusUpdate]) {
    let now = crate::util::now();
    if let Some(next) = statuses
        .iter()
        .filter(|status| status.is_live(now))
        .map(|status| status.timestamp + STATUS_LIFE_SECS)
        .min()
    {
        ctx.request_repaint_after(std::time::Duration::from_secs((next - now).max(1) as u64));
    }
}

/// One poster's run of statuses, oldest first, with their newest time.
#[derive(Clone, Debug)]
pub struct Group {
    pub sender: ChatId,
    pub name: String,
    pub statuses: Vec<StatusUpdate>,
}

impl Group {
    /// The newest time in the run.
    pub fn latest(&self) -> i64 {
        self.statuses
            .last()
            .map(|status| status.timestamp)
            .unwrap_or(0)
    }

    /// Whether these are our own posts.
    pub fn ours(&self) -> bool {
        self.statuses.iter().any(|status| status.from_me)
    }

    /// The name the list and the viewer give the poster: ours are "My
    /// status", as on the phone.
    pub fn title(&self, locale: Locale) -> String {
        if self.ours() {
            gettext(locale, "My status").into_owned()
        } else {
            self.name.clone()
        }
    }

    /// How many posts this device has not shown yet.
    pub fn unseen(&self) -> usize {
        self.statuses.iter().filter(|status| !status.viewed).count()
    }

    /// Where the viewer opens this run: the first post not shown yet, as
    /// on the phone, or the first post when all of them have been seen.
    pub fn first_unseen(&self) -> usize {
        self.statuses
            .iter()
            .position(|status| !status.viewed)
            .unwrap_or(0)
    }
}

/// The actions opening a poster's run in the viewer: opening lands on the
/// first post, then the viewer steps to the first unseen one, so posts
/// already seen are not replayed before the new ones.
fn open_actions(group: &Group) -> Vec<Action> {
    let mut actions = vec![Action::OpenStatusSender(group.sender.clone())];
    actions.extend(std::iter::repeat_n(
        Action::NextStatus,
        group.first_unseen(),
    ));
    actions
}

/// Groups the statuses still inside their 24 hours by poster: ours first,
/// then the rest by their newest post, each run oldest first so the viewer
/// plays them in order.
pub fn grouped(statuses: &[StatusUpdate]) -> Vec<Group> {
    let now = crate::util::now();
    let mut groups: Vec<Group> = Vec::new();
    for status in statuses.iter().filter(|status| status.is_live(now)) {
        match groups
            .iter_mut()
            .find(|group| group.sender == status.sender)
        {
            Some(group) => group.statuses.push(status.clone()),
            None => groups.push(Group {
                sender: status.sender.clone(),
                name: status.display_name(),
                statuses: vec![status.clone()],
            }),
        }
    }
    for group in &mut groups {
        group.statuses.sort_by_key(|status| status.timestamp);
    }
    groups.sort_by(|left, right| {
        right
            .ours()
            .cmp(&left.ours())
            .then_with(|| right.latest().cmp(&left.latest()))
    });
    groups
}

/// Names are resolved when drawn, so contact changes also reach posts that
/// were filed earlier. Keep the archived label when there is no saved name.
fn groups_for_app(app: &App) -> Vec<Group> {
    let mut groups = grouped(&app.statuses);
    for group in &mut groups {
        if !group.ours()
            && let Some(name) = app
                .contacts
                .get(&group.sender)
                .and_then(|contact| contact.full_name.as_ref())
                .filter(|name| !name.trim().is_empty())
        {
            group.name.clone_from(name);
        }
    }
    groups
}

/// Stable id of a poster's row, for tests.
pub fn row_id(sender: &str) -> egui::Id {
    egui::Id::unique(("status-row", sender))
}

/// The list pane under the header: one row per poster.
pub fn list(app: &mut App, ui: &mut egui::Ui) {
    super::chats::publish_blur_config(app, ui);
    let palette = app.palette;
    schedule_expiry(ui.ctx(), &app.statuses);
    let groups = groups_for_app(app);
    // Followed channels live under Updates, as on the phone; the chat
    // list keeps them in their own chip, so without this section they
    // looked absent.
    let mut channels: Vec<crate::model::Chat> = app
        .chats
        .iter()
        .filter(|chat| chat.is_channel() && !chat.archived && !chat.left)
        .cloned()
        .collect();
    channels.sort_by_key(|chat| std::cmp::Reverse(chat.last_activity));
    let mut actions = Vec::new();
    // The rows start right under the header, as the chat header's line.
    ui.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::vertical()
        .id_salt("status-list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // Our own entry always shows, as on the phone, even before
            // anything is posted: tapping it writes a status.
            if !groups.iter().any(|group| group.ours()) {
                my_status_row(app, ui, &mut actions);
            }
            if groups.is_empty() && channels.is_empty() {
                let (title, body) = if app.statuses_loaded {
                    (
                        gettext(app.locale, "No updates"),
                        gettext(
                            app.locale,
                            "Status updates from your contacts, and the ones you post, appear here for 24 hours.",
                        ),
                    )
                } else {
                    (
                        gettext(app.locale, "Loading…"),
                        gettext(app.locale, "Reading this account's status updates."),
                    )
                };
                Frame::new()
                    .inner_margin(Margin::symmetric(24, 0))
                    .show(ui, |ui| {
                        widgets::empty_state(
                            ui,
                            &palette,
                            Icon::CircleDashed,
                            title.as_ref(),
                            body.as_ref(),
                        );
                    });
                return;
            }
            for group in &groups {
                row(app, ui, group, &mut actions);
            }
            if !channels.is_empty() {
                ui.add_space(GAP);
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 4))
                    .show(ui, |ui| {
                        widgets::rich_text(
                            ui,
                            gettext(app.locale, "Channels").as_ref(),
                            theme::semibold(14.0),
                            palette.text,
                        );
                    });
                for channel in &channels {
                    channel_row(app, ui, channel, &mut actions);
                }
            }
        });
    app.actions.extend(actions);
}

/// What a poster's row says under their name: how many posts, and how many
/// of them are new.
fn row_summary(locale: Locale, group: &Group) -> String {
    let count = group.statuses.len();
    let summary = if count == 1 {
        gettext(locale, "1 update").into_owned()
    } else {
        gettext(locale, "{count} updates").replace("{count}", &count.to_string())
    };
    match group.unseen() {
        0 => summary,
        unseen => format!(
            "{summary} · {}",
            gettext(locale, "{count} new").replace("{count}", &unseen.to_string())
        ),
    }
}

/// One poster's row, laid out as a chat row is: their picture with a ring
/// (the accent's while something is unseen), their name, what they posted,
/// and when.
fn row(app: &mut App, ui: &mut egui::Ui, group: &Group, actions: &mut Vec<Action>) {
    super::mirror::row(ui, |ui| row_ltr(app, ui, group, actions))
}

fn row_ltr(app: &mut App, ui: &mut egui::Ui, group: &Group, actions: &mut Vec<Action>) {
    use super::chats::row_layout as layout;
    let palette = app.palette;
    let locale = app.locale;
    let selected =
        app.status_viewer.as_deref() == Some(group.sender.as_str()) && !app.status_composing;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, theme::ROW_HEIGHT), Sense::hover());
    let response = ui
        .interact(rect, row_id(&group.sender), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    theme::reveal_focus(&response);
    let unseen = group.unseen() > 0;
    let stamp = crate::util::chat_stamp(locale, group.latest());
    let summary = row_summary(locale, group);
    let name = group.title(locale);
    let spoken = format!("{name}, {summary}, {stamp}");
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::Button,
            ui.is_enabled(),
            selected,
            spoken.as_str(),
        )
    });
    if response.clicked() {
        actions.extend(open_actions(group));
    }
    if !ui.is_rect_visible(rect) {
        return;
    }
    if selected {
        widgets::row_highlight(ui, &palette, rect, palette.surface_active);
    } else if response.hovered() {
        widgets::row_highlight(ui, &palette, rect, palette.surface_hover);
    }
    let avatar_rect = Rect::from_center_size(
        pos2(rect.left() + layout::AVATAR_CENTER, rect.center().y),
        Vec2::splat(layout::AVATAR),
    );
    let picture = app.avatar(&group.sender);
    widgets::paint_avatar(
        ui,
        &palette,
        avatar_rect,
        &group.name,
        &group.sender,
        picture.as_deref(),
    );
    // Censored until hovered, or opened beside the list, as a chat row is.
    let censored = app.settings.blur_status && !response.hovered() && !selected;
    if censored {
        super::chats::paint_censor_circle(
            ui,
            avatar_rect.center(),
            avatar_rect.width() / 2.0,
            palette.dark,
            app.settings.blur_intensity,
            super::chats::censor_seed(&group.sender),
            false,
        );
    }
    // The ring stands clear of the picture, inside the row's highlight.
    ui.painter().circle_stroke(
        avatar_rect.center(),
        layout::AVATAR / 2.0 + RING_GAP + RING_WIDTH / 2.0,
        (
            RING_WIDTH,
            if unseen {
                palette.accent
            } else {
                palette.outline
            },
        ),
    );
    let left = rect.left() + layout::TEXT_LEFT;
    let right = rect.right() - layout::RIGHT_INSET;
    let (stamp_color, line_color) = if unseen {
        (palette.accent, palette.secondary)
    } else {
        (palette.dim, palette.dim)
    };
    let stamp =
        ui.painter()
            .bidi_layout_no_wrap(stamp, theme::regular(layout::STAMP_SIZE), stamp_color);
    let name_top = rect.top() + layout::NAME_TOP;
    ui.painter().galley(
        pos2(right - stamp.size().x, name_top + 1.0),
        stamp.clone(),
        stamp_color,
    );
    let name_font = if unseen {
        theme::semibold(layout::NAME_SIZE)
    } else {
        theme::medium(layout::NAME_SIZE)
    };
    let name_width = (right - stamp.size().x - 8.0 - left).max(0.0);
    let name_line = widgets::line(ui, &name, name_font, palette.text, name_width, 1);
    let summary_line = widgets::line(
        ui,
        &summary,
        theme::regular(layout::LINE_SIZE),
        line_color,
        (right - left).max(0.0),
        1,
    );
    if censored {
        super::chats::paint_blurred(
            &name_line,
            ui,
            pos2(left, name_top),
            palette.text,
            app.settings.blur_intensity,
        );
        super::chats::paint_blurred(
            &summary_line,
            ui,
            pos2(left, rect.top() + layout::LINE_TOP),
            line_color,
            app.settings.blur_intensity,
        );
    } else {
        name_line.paint(ui, pos2(left, name_top), palette.text);
        summary_line.paint(ui, pos2(left, rect.top() + layout::LINE_TOP), line_color);
    }
}

/// One followed channel under Updates: picture, name, latest post and
/// when; a click opens the channel like any chat.
fn channel_row(
    app: &mut App,
    ui: &mut egui::Ui,
    channel: &crate::model::Chat,
    actions: &mut Vec<Action>,
) {
    use super::chats::row_layout as layout;
    let palette = app.palette;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, theme::ROW_HEIGHT), Sense::hover());
    let response = ui
        .interact(
            rect,
            egui::Id::unique(("channel-row", &channel.id)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    theme::reveal_focus(&response);
    if response.clicked() {
        actions.push(Action::OpenChat(channel.id.clone()));
    }
    if !ui.is_rect_visible(rect) {
        return;
    }
    if response.hovered() {
        widgets::row_highlight(ui, &palette, rect, palette.surface_hover);
    }
    let avatar_rect = Rect::from_center_size(
        pos2(rect.left() + layout::AVATAR_CENTER, rect.center().y),
        Vec2::splat(layout::AVATAR),
    );
    let picture = app.avatar(&channel.id);
    widgets::paint_avatar(
        ui,
        &palette,
        avatar_rect,
        &channel.name,
        &channel.id,
        picture.as_deref(),
    );
    let censored = app.settings.blur_status && !response.hovered();
    if censored {
        super::chats::paint_censor_circle(
            ui,
            avatar_rect.center(),
            avatar_rect.width() / 2.0,
            palette.dark,
            app.settings.blur_intensity,
            super::chats::censor_seed(&channel.id),
            false,
        );
    }
    let left = rect.left() + layout::TEXT_LEFT;
    let right = rect.right() - layout::RIGHT_INSET;
    let stamp = if channel.last_activity > 0 {
        crate::util::chat_stamp(app.locale, channel.last_activity)
    } else {
        String::new()
    };
    let stamp_galley =
        ui.painter()
            .bidi_layout_no_wrap(stamp, theme::regular(layout::STAMP_SIZE), palette.dim);
    let name_top = rect.top() + layout::NAME_TOP;
    ui.painter().galley(
        pos2(right - stamp_galley.size().x, name_top + 1.0),
        stamp_galley.clone(),
        palette.dim,
    );
    let name_width = (right - stamp_galley.size().x - 8.0 - left).max(0.0);
    let name_line = widgets::line(
        ui,
        &channel.name,
        theme::medium(layout::NAME_SIZE),
        palette.text,
        name_width,
        1,
    );
    let summary = channel
        .last
        .as_ref()
        .map(|last| last.summary.clone())
        .unwrap_or_else(|| gettext(app.locale, "Channel").into_owned());
    let summary_line = widgets::line(
        ui,
        &summary,
        theme::regular(layout::LINE_SIZE),
        palette.secondary,
        (right - left).max(0.0),
        1,
    );
    if censored {
        super::chats::paint_blurred(
            &name_line,
            ui,
            pos2(left, name_top),
            palette.text,
            app.settings.blur_intensity,
        );
        super::chats::paint_blurred(
            &summary_line,
            ui,
            pos2(left, rect.top() + layout::LINE_TOP),
            palette.secondary,
            app.settings.blur_intensity,
        );
    } else {
        name_line.paint(ui, pos2(left, name_top), palette.text);
        summary_line.paint(
            ui,
            pos2(left, rect.top() + layout::LINE_TOP),
            palette.secondary,
        );
    }
}

/// The ring around a poster's picture: its width, and its gap to the picture.
const RING_WIDTH: f32 = 2.0;
const RING_GAP: f32 = 2.0;

/// The pane beside the list: the viewer, the composer, or what Updates is.
pub fn show(app: &mut App, ui: &mut egui::Ui) {
    super::chats::publish_blur_config(app, ui);
    schedule_expiry(ui.ctx(), &app.statuses);
    // The header and the body meet with no gap: the body keeps its own room.
    ui.spacing_mut().item_spacing.y = 0.0;
    if app.status_composing {
        composer(app, ui);
    } else if let Some(sender) = app.status_viewer.clone() {
        viewer(app, ui, &sender);
    } else {
        let palette = app.palette;
        widgets::empty_state(
            ui,
            &palette,
            Icon::CircleDashed,
            gettext(app.locale, "Updates").as_ref(),
            gettext(
                app.locale,
                "Click a person to see their status. Updates disappear after 24 hours.",
            )
            .as_ref(),
        );
    }
}

/// Where the pane's header was last laid out, for layout tests.
pub(crate) fn header_rect_id() -> egui::Id {
    egui::Id::unique("updates-header")
}

/// The pane's header, as tall as the chat header and laid out as it is: a
/// picture when the pane shows a person's posts, the title with a line
/// under it, and Close at the right. Returns whether Close was clicked.
fn header(
    app: &mut App,
    ui: &mut egui::Ui,
    person: Option<(&str, &str)>,
    title: &str,
    subtitle: Option<&str>,
) -> bool {
    let palette = app.palette;
    let mut close = false;
    let rect = Frame::new()
        .fill(palette.panel)
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            let room = super::pane::caption_header(ui, vec2(14.0, 8.0));
            // The window's caption buttons keep their corners, so the room
            // for them stays on its side when the row is mirrored.
            let rtl = super::mirror::rtl(ui.ctx());
            super::mirror::horizontal(ui, rtl, |ui| {
                ui.set_min_height(super::conversation::HEADER_ROW);
                let (start, end) = if rtl {
                    (room.right, room.left)
                } else {
                    (room.left, room.right)
                };
                ui.add_space(start);
                ui.with_layout(super::mirror::from_end(ui, Align::Center), |ui| {
                    ui.add_space(end);
                    close = theme::icon_button(
                        ui,
                        Icon::X,
                        18.0,
                        palette.secondary,
                        palette.text,
                        gettext(app.locale, "Close").as_ref(),
                    )
                    .clicked();
                    ui.with_layout(super::mirror::from_start(ui, Align::Center), |ui| {
                        if let Some((name, id)) = person {
                            let picture = app.avatar(id);
                            widgets::avatar(ui, &palette, name, id, 40.0, picture.as_deref());
                            ui.add_space(4.0);
                        }
                        let width = ui.available_width().max(1.0);
                        let start = if rtl { Align::Max } else { Align::Min };
                        ui.allocate_ui_with_layout(
                            vec2(width, 40.0),
                            match subtitle {
                                // The name and the line under it align with
                                // the picture's edges, as the chat header's.
                                Some(_) => super::mirror::down(ui),
                                None => super::mirror::from_start(ui, Align::Center),
                            },
                            |ui| match subtitle {
                                Some(subtitle) => {
                                    widgets::rich_text(
                                        ui,
                                        title,
                                        theme::semibold(15.0),
                                        palette.text,
                                    );
                                    ui.with_layout(Layout::bottom_up(start), |ui| {
                                        widgets::rich_text(
                                            ui,
                                            subtitle,
                                            theme::regular(12.5),
                                            palette.secondary,
                                        );
                                    });
                                }
                                None => {
                                    widgets::rich_text(
                                        ui,
                                        title,
                                        theme::semibold(17.0),
                                        palette.text,
                                    );
                                }
                            },
                        );
                    });
                });
            });
        })
        .response
        .rect;
    ui.ctx()
        .data_mut(|data| data.insert_temp(header_rect_id(), rect));
    // The hairline sits inside the header, as the chat header's does. A
    // vibrant chat header has none, so this one has none either.
    if !palette.vibrant() {
        ui.painter().rect_filled(
            Rect::from_x_y_ranges(rect.x_range(), (rect.bottom() - 1.0)..=rect.bottom()),
            0.0,
            palette.outline,
        );
    }
    close
}

/// The pane's body under its header, with [`PAD`] on every side.
fn body(palette: &Palette, ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(palette.panel)
        .inner_margin(Margin::same(PAD as i8))
        .show(ui, |ui| {
            let size = ui.available_size();
            ui.set_min_size(size);
            ui.set_max_size(size);
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            contents(ui);
        });
}

/// Where the shown post's card was last laid out, for layout tests.
pub(crate) fn card_rect_id() -> egui::Id {
    egui::Id::unique("updates-card")
}

/// The poster's run of statuses, one at a time, with a bar for each.
fn viewer(app: &mut App, ui: &mut egui::Ui, sender: &str) {
    let palette = app.palette;
    let locale = app.locale;
    let groups = groups_for_app(app);
    let Some(group) = groups
        .into_iter()
        .find(|group| group.sender == sender && !group.statuses.is_empty())
    else {
        // The poster's statuses expired or were revoked: the page closes the
        // viewer after drawing, as it applies every action.
        app.actions.push(Action::CloseStatusViewer);
        return;
    };
    // A local clamp keeps the drawing safe; the stored position is
    // normalized where actions are applied.
    let index = app.status_index.min(group.statuses.len() - 1);
    let status = group.statuses[index].clone();
    // What is drawn is seen: the app marks it, when the window shows it.
    // A censored post is not seen yet; it is marked below, on reveal.
    if !status.viewed && !app.settings.blur_status {
        app.actions.push(Action::MarkStatusViewed {
            id: status.id.clone(),
            sender: group.sender.clone(),
        });
    }
    let stamp = crate::util::chat_stamp(locale, status.timestamp);
    let title = group.title(locale);
    if header(
        app,
        ui,
        Some((&group.name, &group.sender)),
        &title,
        Some(&stamp),
    ) {
        app.actions.push(Action::CloseStatusViewer);
    }
    let mut actions = Vec::new();
    // Whether this post is revealed: hovered, or clicked once (the latch
    // is per post, so stepping to the next post censors again).
    let mut revealed = !app.settings.blur_status;
    body(&palette, ui, |ui| {
        progress(ui, &palette, group.statuses.len(), index);
        ui.add_space(GAP);
        let footer = 86.0;
        let room = ui.available_size();
        let (card, _) =
            ui.allocate_exact_size(vec2(room.x, (room.y - footer).max(120.0)), Sense::hover());
        ui.ctx()
            .data_mut(|data| data.insert_temp(card_rect_id(), card));
        if app.settings.blur_status {
            let latch = egui::Id::unique("status-blur-revealed");
            let clicked = ui.input(|input| {
                input.pointer.primary_clicked()
                    && input
                        .pointer
                        .interact_pos()
                        .is_some_and(|pos| card.contains(pos))
            });
            if clicked {
                ui.ctx()
                    .data_mut(|data| data.insert_temp(latch, status.id.clone()));
            }
            revealed = ui.rect_contains_pointer(card)
                || ui
                    .ctx()
                    .data(|data| data.get_temp::<String>(latch))
                    .as_deref()
                    == Some(status.id.as_str());
        }
        if revealed && !status.viewed && app.settings.blur_status {
            actions.push(Action::MarkStatusViewed {
                id: status.id.clone(),
                sender: group.sender.clone(),
            });
        }
        post(app, ui, card, &status, !revealed, &mut actions);
        if !revealed {
            // Over the post and its caption; the arrows and Save below
            // are painted after, so they stay usable.
            super::chats::paint_censor(
                ui,
                card,
                f32::from(CARD_RADIUS),
                palette.dark,
                app.settings.blur_intensity,
                super::chats::censor_seed(&status.id),
                true,
            );
        }
        // Previous and Next ride on the card's edges, as on the phone.
        let arrow = |ui: &mut egui::Ui, center: egui::Pos2, icon: Icon, label: &str| {
            let rect = Rect::from_center_size(center, Vec2::splat(ARROW));
            ui.painter()
                .circle_filled(center, ARROW / 2.0, Color32::from_black_alpha(90));
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
            );
            theme::icon_button(
                &mut child,
                icon,
                18.0,
                Color32::WHITE,
                Color32::WHITE,
                label,
            )
            .clicked()
        };
        let inset = GAP + ARROW / 2.0;
        if index > 0
            && arrow(
                ui,
                pos2(card.left() + inset, card.center().y),
                Icon::ChevronLeft,
                gettext(locale, "Previous").as_ref(),
            )
        {
            actions.push(Action::PreviousStatus);
        }
        if index + 1 < group.statuses.len()
            && arrow(
                ui,
                pos2(card.right() - inset, card.center().y),
                Icon::ChevronRight,
                gettext(locale, "Next").as_ref(),
            )
        {
            actions.push(Action::NextStatus);
        }
        // Save this post into the download folder, from the card's corner.
        if matches!(
            status.content,
            Content::Text { .. } | Content::Image { .. } | Content::Video { .. }
        ) && arrow(
            ui,
            pos2(card.right() - inset, card.bottom() - inset),
            Icon::Download,
            gettext(locale, "Save status").as_ref(),
        ) {
            actions.push(Action::SaveStatus {
                id: status.id.clone(),
            });
        }
        ui.add_space(GAP);
        if status.from_me {
            // Who viewed our post, from read receipts.
            let viewers = &status.viewers;
            widgets::rich_text(
                ui,
                &format!(
                    "{} {}",
                    viewers.len(),
                    gettext(locale, "viewed your status").as_ref()
                ),
                theme::semibold(13.0),
                palette.text,
            );
            let names: Vec<String> = viewers
                .iter()
                .take(12)
                .map(|(viewer, _)| app.display_name(viewer))
                .collect();
            if !names.is_empty() {
                widgets::rich_text(
                    ui,
                    &names.join(", "),
                    theme::regular(12.5),
                    palette.secondary,
                );
            }
        } else {
            ui.horizontal(|ui| {
                for emoji in [
                    "\u{2764}\u{fe0f}",
                    "\u{1f602}",
                    "\u{1f62e}",
                    "\u{1f622}",
                    "\u{1f64f}",
                ] {
                    if ui.button(emoji).clicked() {
                        actions.push(Action::ReactStatus {
                            id: status.id.clone(),
                            sender: group.sender.clone(),
                            emoji: emoji.to_owned(),
                        });
                    }
                }
            });
            let draft_id = egui::Id::new(("status-reply", &status.id));
            let mut draft: String = ui
                .ctx()
                .data(|data| data.get_temp(draft_id).unwrap_or_default());
            ui.horizontal(|ui| {
                let field = ui.add(
                    egui::TextEdit::singleline(&mut draft)
                        .hint_text(gettext(locale, "Reply to status").as_ref())
                        .desired_width((ui.available_width() - 90.0).max(80.0)),
                );
                let send = ui.button(gettext(locale, "Send").as_ref()).clicked()
                    || (field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)));
                if send && !draft.trim().is_empty() {
                    actions.push(Action::ReplyStatus {
                        id: status.id.clone(),
                        sender: group.sender.clone(),
                        text: draft.trim().to_owned(),
                    });
                    draft.clear();
                }
            });
            ui.ctx().data_mut(|data| data.insert_temp(draft_id, draft));
        }
    });
    if app.settings.blur_status && !revealed {
        // The poster's picture and name in the header are censored with
        // the post, until the pointer is over the header itself. Close
        // at the right end stays clear.
        let header = ui
            .ctx()
            .data(|data| data.get_temp::<Rect>(header_rect_id()));
        if let Some(header) = header.filter(|header| !ui.rect_contains_pointer(*header)) {
            let cover = Rect::from_min_max(
                header.min,
                pos2((header.right() - 52.0).max(header.left()), header.bottom()),
            );
            super::chats::paint_censor(
                ui,
                cover,
                0.0,
                palette.dark,
                app.settings.blur_intensity,
                super::chats::censor_seed(&group.sender),
                false,
            );
        }
    }
    // Arrow keys step through the run while no field holds the keyboard.
    if !ui.memory(|memory| memory.focused().is_some()) {
        if ui.input(|input| input.key_pressed(Key::ArrowRight)) && index + 1 < group.statuses.len()
        {
            actions.push(Action::NextStatus);
        }
        if ui.input(|input| input.key_pressed(Key::ArrowLeft)) && index > 0 {
            actions.push(Action::PreviousStatus);
        }
    }
    app.actions.extend(actions);
}

/// The round buttons on a card's edges that step through a run.
const ARROW: f32 = 36.0;

/// The largest rect of `image`'s aspect ratio that fits inside `card`,
/// centred on it: a portrait post fills the card's height, a landscape
/// one its width, and neither is stretched or cropped.
fn contain_rect(image: Vec2, card: Rect) -> Rect {
    if image.x <= 0.0 || image.y <= 0.0 || card.width() <= 0.0 || card.height() <= 0.0 {
        return card;
    }
    let scale = (card.width() / image.x).min(card.height() / image.y);
    Rect::from_center_size(card.center(), image * scale)
}

/// One post on its card filling `card`: text on its background, a picture
/// or video with its caption, or what WhatsApp sent that this page does not
/// show.
fn post(
    app: &App,
    ui: &mut egui::Ui,
    card: Rect,
    status: &StatusUpdate,
    censored: bool,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let locale = app.locale;
    let radius = egui::CornerRadius::same(CARD_RADIUS);
    // Room for the arrows on both sides of whatever the card holds.
    let inner = card.shrink2(vec2(GAP * 2.0 + ARROW, PAD));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::top_down(Align::Center)),
    );
    let ui = &mut child;
    match &status.content {
        Content::Text { text, .. } => {
            ui.painter().rect_filled(
                card,
                radius,
                background_color(status.background.unwrap_or(BACKGROUNDS[0])),
            );
            // Laid out as a message body is, so Arabic and Hebrew read
            // right to left (#1409), with each row centred on the card.
            let laid = widgets::paragraph(
                ui,
                text,
                theme::semibold(22.0),
                Color32::WHITE,
                inner.width(),
                Align::Center,
            );
            let height = laid.size().y;
            // Long statuses scroll inside the card instead of leaving it.
            egui::ScrollArea::vertical()
                .id_salt(("status-text", &status.id))
                .max_height(inner.height())
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(((inner.height() - height) / 2.0).max(0.0));
                        laid.show(ui, Color32::WHITE);
                    });
                });
        }
        Content::Image { caption, media, .. } => {
            // Like the phone: the whole picture at its own aspect ratio,
            // as tall (or wide) as the card, over a dimmed cover-cropped
            // copy of itself filling the rest. Never stretched: egui's
            // widget sizing fits the *whole* texture inside the requested
            // size and ignores the uv crop, so a cover uv handed to
            // `ui.put` was squeezed into the contained rect (gepeng).
            // `paint_at` paints exactly the rect given, so both layers
            // keep their aspect.
            ui.painter().rect_filled(card, radius, Color32::BLACK);
            let path = media.path.as_deref().filter(|path| path.is_file());
            match path {
                Some(path) => {
                    let image = widgets::file_image(ui, path);
                    match image.load_for_size(ui.ctx(), card.size()) {
                        Ok(egui::load::TexturePoll::Ready { texture }) => {
                            let size = texture.size;
                            image
                                .clone()
                                .uv(crate::wallpaper::cover_uv(size, card.size()))
                                .corner_radius(CARD_RADIUS)
                                .tint(Color32::from_gray(90))
                                .paint_at(ui, card);
                            ui.painter()
                                .rect_filled(card, radius, Color32::from_black_alpha(110));
                            let fitted = contain_rect(size, card);
                            image
                                .corner_radius(if fitted == card { CARD_RADIUS } else { 0 })
                                .paint_at(ui, fitted);
                        }
                        _ => {
                            let disc = Rect::from_center_size(card.center(), Vec2::splat(64.0));
                            theme::paint_spinner(ui, disc, 28.0, palette.text);
                        }
                    }
                }
                // Censored: no blind Try-again button under the mosaic.
                None if censored => {}
                None => missing(
                    ui,
                    &palette,
                    card,
                    MissingMedia {
                        failed: media.path.is_some() || status.download_failed,
                        downloading: gettext(locale, "Downloading the picture…"),
                        could_not: gettext(locale, "Could not download the picture"),
                        try_again: gettext(locale, "Try again"),
                    },
                    &status.id,
                    actions,
                ),
            }
            if let Some(caption) = caption {
                caption_overlay(ui, card, caption, 0.0);
            }
        }
        Content::Video { caption, media, .. } => {
            ui.painter().rect_filled(card, radius, Color32::BLACK);
            // A censored clip does not start: its sound would give it
            // away, and the mosaic covers the card in the viewer anyway.
            let path = if censored {
                None
            } else {
                media.path.as_deref().filter(|path| path.is_file())
            };
            let playing = path.and_then(|_| app.video.status(&status.id));
            match path {
                Some(path) => clip(
                    app,
                    ui,
                    ClipArea {
                        picture: card,
                        controls: controls_area(card, card),
                    },
                    status,
                    path,
                    playing,
                    actions,
                ),
                // Censored: nothing under the mosaic, and no blind
                // Try-again button to click through it.
                None if censored => {}
                None => {
                    let failed = media.path.is_some() || status.download_failed;
                    // A clip downloads once its post is on screen.
                    if !failed {
                        actions.push(Action::FetchStatusVideo {
                            id: status.id.clone(),
                        });
                    }
                    missing(
                        ui,
                        &palette,
                        card,
                        MissingMedia {
                            failed,
                            downloading: gettext(locale, "Downloading the video…"),
                            could_not: gettext(locale, "Could not download the video"),
                            try_again: gettext(locale, "Try again"),
                        },
                        &status.id,
                        actions,
                    );
                }
            }
            if let Some(caption) = caption {
                // Above the player's controls along the foot.
                caption_overlay(ui, card, caption, 52.0);
            }
        }
        other => {
            ui.painter().rect_filled(card, radius, palette.surface);
            ui.add_space(((inner.height() - 20.0) / 2.0).max(0.0));
            theme::text(
                ui,
                other.summary_in(locale).as_str(),
                theme::regular(14.0),
                palette.secondary,
            );
        }
    }
}

/// A caption over the foot of a full-bleed picture or clip, as on the
/// phone: white centred text on a translucent black band. `lift` keeps it
/// clear of a video's controls.
fn caption_overlay(ui: &mut egui::Ui, card: Rect, caption: &str, lift: f32) {
    let width = (card.width() - 32.0).max(0.0);
    let laid = widgets::paragraph(
        ui,
        caption,
        theme::regular(14.5),
        Color32::WHITE,
        width,
        Align::Center,
    );
    let band_height = laid.size().y + 24.0;
    let band = Rect::from_min_max(
        pos2(card.left(), card.bottom() - lift - band_height),
        pos2(card.right(), card.bottom() - lift),
    );
    ui.painter().rect_filled(
        band,
        egui::CornerRadius {
            nw: 0,
            ne: 0,
            sw: if lift > 0.0 { 0 } else { CARD_RADIUS },
            se: if lift > 0.0 { 0 } else { CARD_RADIUS },
        },
        Color32::from_black_alpha(150),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(band.shrink2(vec2(16.0, 12.0)))
            .layout(Layout::top_down(Align::Center)),
    );
    laid.show(&mut child, Color32::WHITE);
}

/// What a post says while its picture or video is not here.
struct MissingMedia<'a> {
    failed: bool,
    downloading: std::borrow::Cow<'a, str>,
    could_not: std::borrow::Cow<'a, str>,
    try_again: std::borrow::Cow<'a, str>,
}

/// A picture or video still downloading, or one that could not, with Try
/// again while the post is live.
fn missing(
    ui: &mut egui::Ui,
    palette: &Palette,
    area: Rect,
    texts: MissingMedia<'_>,
    id: &str,
    actions: &mut Vec<Action>,
) {
    let message = if texts.failed {
        texts.could_not
    } else {
        texts.downloading
    };
    let mut middle = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .layout(Layout::top_down(Align::Center)),
    );
    let height = if texts.failed { 64.0 } else { 20.0 };
    middle.add_space(((area.height() - height) / 2.0).max(0.0));
    theme::text(
        &mut middle,
        message.as_ref(),
        theme::regular(14.0),
        palette.secondary,
    );
    if texts.failed {
        middle.add_space(8.0);
    }
    if texts.failed
        && theme::icon_button(
            &mut middle,
            Icon::Refresh,
            18.0,
            palette.secondary,
            palette.text,
            texts.try_again.as_ref(),
        )
        .clicked()
    {
        actions.push(Action::RetryStatusMedia { id: id.to_owned() });
    }
}

/// The narrowest bar that holds the video's play button, time, seek track,
/// speed and sound without overlapping.
const CONTROLS_MIN_WIDTH: f32 = 240.0;

/// Where a status clip's controls go: along the clip's foot, but at least
/// [`CONTROLS_MIN_WIDTH`] wide (as far as the card allows), so a tall clip in
/// a short window keeps its seek track and buttons apart.
fn controls_area(picture: Rect, room: Rect) -> Rect {
    let width = picture
        .width()
        .max(CONTROLS_MIN_WIDTH)
        .min(room.width().max(picture.width()));
    let left = (picture.center().x - width / 2.0)
        .max(room.left())
        .min(room.right() - width);
    Rect::from_min_max(
        pos2(left, picture.top()),
        pos2(left + width, picture.bottom()),
    )
}

/// Where a status clip draws: the picture, and the bar under its controls.
struct ClipArea {
    picture: Rect,
    controls: Rect,
}

/// A downloaded video status, played by the chats' video player: it starts
/// on its own when its post is reached, a click on it pauses or plays it,
/// and the chats' controls run along its bottom.
fn clip(
    app: &App,
    ui: &mut egui::Ui,
    ClipArea {
        picture: area,
        controls,
    }: ClipArea,
    status: &StatusUpdate,
    path: &std::path::Path,
    playing: Option<crate::video::Status>,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let play = || Action::PlayVideo {
        message: status.id.clone(),
        path: path.to_owned(),
    };
    // Once per visit: a clip that ended, or that the system player took,
    // waits for a click instead of starting over.
    if app.video_status.as_deref() != Some(status.id.as_str()) {
        actions.push(play());
    }
    // The player pauses a clip it is not told is on screen.
    app.video.saw(&status.id);
    let frame = playing.as_ref().and_then(|playing| playing.frame.clone());
    match &frame {
        Some(frame) => {
            // As the picture post: the whole clip at its own aspect over
            // a dimmed cover-cropped copy of itself, never stretched and
            // never cropped away.
            let size = frame.resolution_vec2();
            ui.painter().image(
                frame.id(),
                area,
                crate::wallpaper::cover_uv(size, area.size()),
                Color32::from_gray(90),
            );
            ui.painter().rect_filled(
                area,
                egui::CornerRadius::same(CARD_RADIUS),
                Color32::from_black_alpha(110),
            );
            ui.painter().image(
                frame.id(),
                contain_rect(size, area),
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            ui.painter().rect_filled(area, 8.0, palette.shadow);
        }
    }
    let response = ui
        .interact(
            area,
            ui.scope_id().with(("status-video", &status.id)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let label = gettext(app.locale, "Play or pause the video");
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label.as_ref())
    });
    theme::reveal_focus(&response);
    if response.clicked() {
        actions.push(play());
    }
    let disc = Rect::from_center_size(area.center(), Vec2::splat(64.0));
    match playing {
        Some(playing) => {
            if frame.is_none() {
                theme::paint_spinner(ui, disc, 28.0, palette.text);
            }
            crate::ui::conversation::video_controls(
                ui,
                &crate::ui::conversation::VideoControls {
                    player: &app.video,
                    locale: app.locale,
                    accent: palette.accent,
                    expanded: false,
                    window: false,
                },
                &status.id,
                path,
                controls,
                &playing,
                actions,
            );
        }
        None => {
            ui.painter()
                .circle_filled(disc.center(), 32.0, palette.shadow);
            theme::paint_icon(ui, Icon::Play, disc, 28.0, palette.text);
        }
    }
}

/// One bar per post in the run: filled for what has been shown.
fn progress(ui: &mut egui::Ui, palette: &Palette, count: usize, index: usize) {
    let count = count.max(1);
    let spacing = 4.0;
    let (strip, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
    let width = (strip.width() - spacing * (count - 1) as f32) / count as f32;
    for position in 0..count {
        let left = strip.left() + position as f32 * (width + spacing);
        let bar = Rect::from_min_size(pos2(left, strip.top()), vec2(width, strip.height()));
        let fill = if position <= index {
            palette.accent
        } else {
            palette.outline
        };
        ui.painter().rect_filled(bar, 1.5, fill);
    }
}

/// "My status" with nothing posted yet: our picture, a plus, and a tap
/// that opens the composer, as on the phone.
fn my_status_row(app: &mut App, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
    use super::chats::row_layout as layout;
    let palette = app.palette;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, theme::ROW_HEIGHT), Sense::hover());
    let response = ui
        .interact(rect, egui::Id::unique("my-status-row"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        actions.push(Action::ComposeStatus);
    }
    if !ui.is_rect_visible(rect) {
        return;
    }
    if response.hovered() {
        widgets::row_highlight(ui, &palette, rect, palette.surface_hover);
    }
    let me = app.me.clone().unwrap_or_default();
    let avatar_rect = Rect::from_center_size(
        pos2(rect.left() + layout::AVATAR_CENTER, rect.center().y),
        Vec2::splat(layout::AVATAR),
    );
    let picture = app.avatar(&me);
    widgets::paint_avatar(
        ui,
        &palette,
        avatar_rect,
        app.me_name.as_deref().unwrap_or(""),
        &me,
        picture.as_deref(),
    );
    let censored = app.settings.blur_status && !response.hovered();
    if censored {
        super::chats::paint_censor_circle(
            ui,
            avatar_rect.center(),
            avatar_rect.width() / 2.0,
            palette.dark,
            app.settings.blur_intensity,
            super::chats::censor_seed(&me),
            false,
        );
    }
    // The plus badge on the picture's corner, as on the phone.
    let badge = pos2(avatar_rect.right() - 4.0, avatar_rect.bottom() - 4.0);
    ui.painter().circle_filled(badge, 9.0, palette.accent);
    ui.painter().text(
        badge,
        egui::Align2::CENTER_CENTER,
        "+",
        theme::semibold(13.0),
        palette.on_accent,
    );
    let left = rect.left() + layout::TEXT_LEFT;
    let name_line = widgets::line(
        ui,
        gettext(app.locale, "My status").as_ref(),
        theme::medium(layout::NAME_SIZE),
        palette.text,
        (rect.right() - layout::RIGHT_INSET - left).max(0.0),
        1,
    );
    let summary_line = widgets::line(
        ui,
        gettext(app.locale, "Tap to add status update").as_ref(),
        theme::regular(layout::LINE_SIZE),
        palette.secondary,
        (rect.right() - layout::RIGHT_INSET - left).max(0.0),
        1,
    );
    if censored {
        super::chats::paint_blurred(
            &name_line,
            ui,
            pos2(left, rect.top() + layout::NAME_TOP),
            palette.text,
            app.settings.blur_intensity,
        );
        super::chats::paint_blurred(
            &summary_line,
            ui,
            pos2(left, rect.top() + layout::LINE_TOP),
            palette.secondary,
            app.settings.blur_intensity,
        );
    } else {
        name_line.paint(ui, pos2(left, rect.top() + layout::NAME_TOP), palette.text);
        summary_line.paint(
            ui,
            pos2(left, rect.top() + layout::LINE_TOP),
            palette.secondary,
        );
    }
}

/// What the audience button in the composer says.
fn audience_label(locale: Locale, audience: Option<&StatusAudience>) -> String {
    let Some(audience) = audience else {
        return gettext(locale, "Who can see my status").into_owned();
    };
    match audience.mode {
        StatusAudienceMode::Contacts => gettext(locale, "My contacts").into_owned(),
        StatusAudienceMode::Except => format!(
            "{} ({})",
            gettext(locale, "My contacts except…").as_ref(),
            audience.user_jids.len()
        ),
        StatusAudienceMode::OnlyShare => format!(
            "{} ({})",
            gettext(locale, "Only share with…").as_ref(),
            audience.user_jids.len()
        ),
        StatusAudienceMode::CloseFriends => format!(
            "{} ({})",
            gettext(locale, "Close friends").as_ref(),
            audience
                .close_friends()
                .map_or(0, |list| list.members.len())
        ),
        StatusAudienceMode::CustomList => audience
            .lists
            .iter()
            .find(|list| list.selected && list.id != "close_friends")
            .map(|list| {
                if list.name.is_empty() {
                    gettext(locale, "Custom list").into_owned()
                } else {
                    list.name.clone()
                }
            })
            .unwrap_or_else(|| gettext(locale, "Custom list").into_owned()),
    }
}

/// The people the draft's current mode picks from, as a mutable list.
fn draft_people(draft: &mut StatusAudience) -> Option<&mut Vec<ChatId>> {
    match draft.mode {
        StatusAudienceMode::Contacts => None,
        StatusAudienceMode::Except | StatusAudienceMode::OnlyShare => Some(&mut draft.user_jids),
        StatusAudienceMode::CloseFriends => {
            if draft.close_friends().is_none() {
                draft.lists.push(StatusAudienceList {
                    id: "close_friends".into(),
                    name: "Close friends".into(),
                    emoji: Some("⭐".into()),
                    members: Vec::new(),
                    selected: false,
                });
            }
            draft
                .lists
                .iter_mut()
                .find(|list| list.id == "close_friends")
                .map(|list| &mut list.members)
        }
        StatusAudienceMode::CustomList => draft
            .lists
            .iter_mut()
            .find(|list| list.selected && list.id != "close_friends")
            .map(|list| &mut list.members),
    }
}

/// The audience picker over the composer: the phone's four choices, with
/// the people each restricted choice names.
fn audience_picker(app: &mut App, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
    if !app.status_audience_open {
        return;
    }
    let locale = app.locale;
    let mut close = false;
    let mut save = false;
    let mut draft = app.status_audience_draft.clone();
    let mut search_text = app.status_audience_search.clone();
    let saving = app.status_audience_saving;
    let palette = app.palette;
    // An opaque panel centred on the window, like the update dialog: the
    // default window frame is Liquid Glass in the iPhone theme, which left
    // this picker translucent, clipped at the top, and tall enough that
    // its Save button fell off the bottom.
    let frame = Frame::new()
        .fill(palette.overlay)
        .stroke(Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(theme::RADIUS + 4))
        .inner_margin(Margin::same(20))
        .shadow(palette.modal_shadow());
    egui::Window::new(gettext(locale, "Who can see my status").as_ref())
        .id(egui::Id::unique("wathunder-status-audience"))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .auto_sized()
        .frame(frame)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ui.ctx(), |ui| {
            ui.set_width(360.0_f32.min((ui.ctx().content_rect().width() - 64.0).max(240.0)));
            ui.horizontal(|ui| {
                theme::text(
                    ui,
                    gettext(locale, "Who can see my status"),
                    theme::bold(17.0),
                    palette.text,
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::icon_button(
                        ui,
                        Icon::X,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &gettext(locale, "Cancel"),
                    )
                    .clicked()
                    {
                        close = true;
                    }
                });
            });
            ui.add_space(10.0);
            let draft = &mut draft;
            for (mode, label) in [
                (StatusAudienceMode::Contacts, gettext(locale, "My contacts")),
                (
                    StatusAudienceMode::Except,
                    gettext(locale, "My contacts except…"),
                ),
                (
                    StatusAudienceMode::OnlyShare,
                    gettext(locale, "Only share with…"),
                ),
                (
                    StatusAudienceMode::CloseFriends,
                    gettext(locale, "Close friends"),
                ),
            ] {
                ui.radio_value(&mut draft.mode, mode, label.as_ref());
            }
            // A custom list the phone made can be picked as it is.
            let custom: Vec<(String, String)> = draft
                .lists
                .iter()
                .filter(|list| list.id != "close_friends")
                .map(|list| (list.id.clone(), list.name.clone()))
                .collect();
            for (id, name) in custom {
                let label = if name.is_empty() {
                    gettext(locale, "Custom list").into_owned()
                } else {
                    name
                };
                let mut picked = draft.mode == StatusAudienceMode::CustomList
                    && draft
                        .lists
                        .iter()
                        .any(|list| list.id == id && list.selected);
                if ui.radio(picked, label).clicked() {
                    draft.mode = StatusAudienceMode::CustomList;
                    for list in &mut draft.lists {
                        if list.id != "close_friends" {
                            list.selected = list.id == id;
                        }
                    }
                    picked = true;
                }
                let _ = picked;
            }
            if draft.mode != StatusAudienceMode::Contacts {
                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut search_text)
                        .hint_text(gettext(locale, "Search contacts").as_ref())
                        .desired_width(f32::INFINITY),
                );
                let search = search_text.to_lowercase();
                let chosen: Vec<ChatId> = draft_people(draft).cloned().unwrap_or_default();
                let mut people: Vec<(ChatId, String)> = app
                    .contacts
                    .values()
                    .filter(|contact| contact.saved)
                    .map(|contact| (contact.id.clone(), app.display_name(&contact.id)))
                    .collect();
                for id in &chosen {
                    if !people.iter().any(|(known, _)| known == id) {
                        people.push((id.clone(), app.display_name(id)));
                    }
                }
                people.sort_by(|left, right| left.1.to_lowercase().cmp(&right.1.to_lowercase()));
                people
                    .retain(|(_, name)| search.is_empty() || name.to_lowercase().contains(&search));
                egui::ScrollArea::vertical()
                    .max_height(
                        (ui.ctx().content_rect().height() - 380.0).clamp(110.0, 260.0),
                    )
                    .show(ui, |ui| {
                        for (id, name) in people {
                            let mut checked = chosen.contains(&id);
                            if ui.checkbox(&mut checked, name).changed()
                                && let Some(list) = draft_people(draft)
                            {
                                if checked {
                                    if !list.contains(&id) {
                                        list.push(id);
                                    }
                                } else {
                                    list.retain(|known| known != &id);
                                }
                            }
                        }
                    });
            }
            ui.separator();
            let restricted_empty = matches!(
                draft.mode,
                StatusAudienceMode::OnlyShare
                    | StatusAudienceMode::CloseFriends
                    | StatusAudienceMode::CustomList
            ) && draft_people(draft).is_none_or(|people| people.is_empty());
            if restricted_empty {
                widgets::rich_text(
                    ui,
                    gettext(locale, "Pick at least one person").as_ref(),
                    theme::regular(12.5),
                    palette.secondary,
                );
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [96.0, 42.0],
                        egui::Button::new(gettext(locale, "Cancel").as_ref()),
                    )
                    .clicked()
                {
                    close = true;
                }
                let save_width = (ui.available_width() - 8.0).max(120.0);
                if ui
                    .add_enabled_ui(!restricted_empty && !saving, |ui| {
                        ui.add_sized(
                            [save_width, 42.0],
                            egui::Button::new(
                                RichText::new(gettext(locale, "Save").as_ref())
                                    .color(palette.on_accent)
                                    .size(15.0),
                            )
                            .fill(palette.accent),
                        )
                    })
                    .inner
                    .clicked()
                {
                    save = true;
                }
            });
        });
    app.status_audience_draft = draft;
    app.status_audience_search = search_text;
    if save {
        actions.push(Action::SetStatusAudience(app.status_audience_draft.clone()));
        app.status_audience_open = false;
    } else if close {
        app.status_audience_open = false;
    }
}

/// Where a new status is written: text on a background, or a picture with a
/// caption, and the button that posts it.
fn composer(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    if header(app, ui, None, gettext(locale, "New status").as_ref(), None) {
        app.actions.push(Action::ComposeStatus);
    }
    let posting = app.status_posting.is_some();
    let mut actions = Vec::new();
    body(&palette, ui, |ui| {
        let card_height = (ui.available_height() - GAP - CONTROLS - 44.0).max(0.0);
        let (card, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), card_height), Sense::hover());
        ui.ctx()
            .data_mut(|data| data.insert_temp(card_rect_id(), card));
        ui.add_space(GAP);
        // Who can see this status, as on the phone: tap to change it, and
        // the change syncs to the phone.
        let audience = audience_label(locale, app.status_audience.as_ref());
        if ui
            .add_sized(
                [ui.available_width(), 36.0],
                egui::Button::new(format!("👁 {audience}")),
            )
            .clicked()
        {
            app.status_audience_draft = app.status_audience.clone().unwrap_or_default();
            app.status_audience_search.clear();
            app.status_audience_open = true;
        }
        ui.add_space(GAP);
        let radius = egui::CornerRadius::same(CARD_RADIUS);
        if let Some(path) = app
            .status_image
            .clone()
            .or_else(|| app.status_video.clone())
        {
            let video = app.status_video.is_some();
            ui.painter().rect_filled(card, radius, palette.surface);
            let area = card.shrink(PAD);
            if video {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.put(
                    area,
                    egui::Label::new(
                        RichText::new(format!("\u{25b6} {name}"))
                            .color(palette.text)
                            .size(16.0),
                    )
                    .wrap(),
                );
            } else {
                ui.put(area, widgets::file_image(ui, &path).max_size(area.size()));
            }
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), CONTROLS),
                super::mirror::from_start(ui, Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    if theme::icon_button(
                        ui,
                        Icon::Trash,
                        18.0,
                        palette.secondary,
                        palette.text,
                        gettext(locale, "Remove the picture").as_ref(),
                    )
                    .clicked()
                    {
                        app.status_image = None;
                        app.status_video = None;
                    }
                    ui.with_layout(super::mirror::from_end(ui, Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = GAP;
                        let post = ui.add_enabled_ui(!posting, |ui| {
                            theme::icon_button(
                                ui,
                                Icon::Send,
                                18.0,
                                palette.accent,
                                palette.accent,
                                gettext(locale, "Post").as_ref(),
                            )
                        });
                        if post.inner.clicked() {
                            let caption = (!app.status_caption.trim().is_empty())
                                .then(|| app.status_caption.trim().to_owned());
                            if video {
                                actions.push(Action::PostStatusVideo {
                                    path: path.clone(),
                                    caption,
                                });
                            } else {
                                actions.push(Action::PostStatusImage {
                                    path: path.clone(),
                                    caption,
                                });
                            }
                        }
                        let hint = gettext(locale, "Caption");
                        ui.add(
                            super::widgets::one_line(&mut app.status_caption)
                                .bidi_hint_text(ui, &*hint, egui::FontSelection::Default)
                                .desired_width(ui.available_width()),
                        )
                        .bidi_hint(&hint);
                    });
                },
            );
            return;
        }
        ui.painter()
            .rect_filled(card, radius, background_color(app.status_background));
        let mut field = ui.new_child(egui::UiBuilder::new().max_rect(card.shrink(PAD)));
        let hint = gettext(locale, "Type a status");
        field
            .add(
                egui::TextEdit::multiline(&mut app.status_text)
                    .bidi_hint_text(
                        ui,
                        RichText::new(&*hint).color(Color32::from_white_alpha(160)),
                        theme::semibold(18.0),
                    )
                    .text_color(Color32::WHITE)
                    .font(theme::semibold(18.0))
                    .align(egui::Align2::CENTER_TOP)
                    .min_size(card.shrink(PAD).size())
                    .desired_width(f32::INFINITY)
                    .frame(egui::Frame::NONE),
            )
            .bidi_hint(&hint);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), CONTROLS),
            super::mirror::from_start(ui, Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for background in BACKGROUNDS {
                    swatch(app, ui, background);
                }
                ui.with_layout(super::mirror::from_end(ui, Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    let ready = !posting && !app.status_text.trim().is_empty();
                    let post = ui.add_enabled_ui(ready, |ui| {
                        theme::icon_button(
                            ui,
                            Icon::Send,
                            18.0,
                            palette.accent,
                            palette.accent,
                            gettext(locale, "Post").as_ref(),
                        )
                    });
                    if post.inner.clicked() {
                        actions.push(Action::PostStatusText {
                            text: app.status_text.trim().to_owned(),
                            background: app.status_background,
                        });
                    }
                    if theme::icon_button(
                        ui,
                        Icon::Image,
                        18.0,
                        palette.secondary,
                        palette.text,
                        gettext(locale, "Add a picture or video").as_ref(),
                    )
                    .clicked()
                    {
                        actions.push(Action::PickStatusImage);
                    }
                });
            },
        );
    });
    audience_picker(app, ui, &mut actions);
    app.actions.extend(actions);
}

/// One background to pick for a text status.
fn swatch(app: &mut App, ui: &mut egui::Ui, background: u32) {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
    let selected = app.status_background == background;
    let name = background_name(app.locale, background);
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::RadioButton,
            ui.is_enabled(),
            selected,
            name.as_ref(),
        )
    });
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .bidi_hover_text(name.as_ref());
    ui.painter()
        .circle_filled(rect.center(), 11.0, background_color(background));
    if selected {
        ui.painter()
            .circle_stroke(rect.center(), 14.0, (2.0, app.palette.accent));
    }
    if response.clicked() {
        app.status_background = background;
    }
}

#[cfg(test)]
mod tests {
    /// A tall clip in a short window keeps controls wide enough to use,
    /// centred on it and inside the card; a wide clip keeps its own width.
    #[test]
    fn a_tall_clip_keeps_room_for_its_controls() {
        use super::{CONTROLS_MIN_WIDTH, controls_area};
        use egui::{Rect, pos2, vec2};
        let room = Rect::from_min_size(pos2(10.0, 0.0), vec2(360.0, 240.0));
        // 9:16 at 240 points tall is 135 wide.
        let picture = Rect::from_center_size(room.center(), vec2(135.0, 240.0));
        let controls = controls_area(picture, room);
        assert_eq!(controls.width(), CONTROLS_MIN_WIDTH);
        assert_eq!(controls.center().x, picture.center().x);
        assert_eq!(controls.bottom(), picture.bottom());
        assert!(room.contains_rect(controls));
        // A card narrower than the minimum gives the controls all of it.
        let narrow = Rect::from_min_size(pos2(0.0, 0.0), vec2(180.0, 240.0));
        let picture = Rect::from_center_size(narrow.center(), vec2(60.0, 240.0));
        assert_eq!(controls_area(picture, narrow), narrow);
        // A wide clip's controls are its own width.
        let picture = Rect::from_center_size(room.center(), vec2(320.0, 180.0));
        assert_eq!(controls_area(picture, room), picture);
    }

    use super::*;

    fn status(id: &str, sender: &str, timestamp: i64, viewed: bool) -> StatusUpdate {
        StatusUpdate {
            id: id.into(),
            sender: sender.into(),
            sender_name: None,
            timestamp,
            from_me: sender == "me@s.whatsapp.net",
            content: Content::text(format!("post {id}")),
            background: None,
            viewed,
            download_failed: false,
            viewers: Vec::new(),
        }
    }

    #[test]
    fn only_mp4_counts_as_a_status_video() {
        use std::path::Path;
        assert!(is_status_video(Path::new("clip.mp4")));
        assert!(is_status_video(Path::new("CLIP.MP4")));
        assert!(!is_status_video(Path::new("photo.jpg")));
        assert!(!is_status_video(Path::new("clip.mov")));
        assert!(!is_status_video(Path::new("no-extension")));
    }

    #[test]
    fn groups_put_ours_first_and_play_oldest_first() {
        let now = crate::util::now();
        let statuses = vec![
            status("a-new", "ada@s.whatsapp.net", now - 100, false),
            status("mine", "me@s.whatsapp.net", now - 300, true),
            status("a-old", "ada@s.whatsapp.net", now - 200, true),
            status("b", "bob@s.whatsapp.net", now - 50, false),
        ];
        let groups = grouped(&statuses);
        assert_eq!(
            groups
                .iter()
                .map(|group| group.sender.as_str())
                .collect::<Vec<_>>(),
            [
                "me@s.whatsapp.net",
                "bob@s.whatsapp.net",
                "ada@s.whatsapp.net"
            ]
        );
        let ada = groups.last().unwrap();
        assert_eq!(
            ada.statuses
                .iter()
                .map(|status| status.id.as_str())
                .collect::<Vec<_>>(),
            ["a-old", "a-new"]
        );
        assert_eq!(ada.unseen(), 1);
        assert_eq!(ada.latest(), now - 100);
    }

    /// Opening a run starts at its first unseen post, not at the first
    /// post: five updates with two new open on the fourth. A run with
    /// nothing new still opens at the start.
    #[test]
    fn opening_a_run_starts_at_the_first_unseen_post() {
        let now = crate::util::now();
        let run = |viewed: [bool; 5]| {
            let statuses: Vec<_> = viewed
                .iter()
                .enumerate()
                .map(|(index, viewed)| {
                    status(
                        &format!("post-{index}"),
                        "ada@s.whatsapp.net",
                        now - 500 + index as i64 * 100,
                        *viewed,
                    )
                })
                .collect();
            grouped(&statuses).pop().unwrap()
        };
        let partly_seen = run([true, true, true, false, false]);
        assert_eq!(partly_seen.first_unseen(), 3);
        assert_eq!(
            open_actions(&partly_seen),
            [
                Action::OpenStatusSender("ada@s.whatsapp.net".into()),
                Action::NextStatus,
                Action::NextStatus,
                Action::NextStatus,
            ]
        );
        // An unseen post before a seen one is still where it opens.
        assert_eq!(run([true, false, true, false, true]).first_unseen(), 1);
        let all_seen = run([true; 5]);
        assert_eq!(all_seen.first_unseen(), 0);
        assert_eq!(
            open_actions(&all_seen),
            [Action::OpenStatusSender("ada@s.whatsapp.net".into())]
        );
        assert_eq!(run([false; 5]).first_unseen(), 0);
    }

    #[test]
    fn updates_prefer_current_saved_names_without_changing_the_posts() {
        use crate::model::Contact;

        let directory = tempfile::tempdir().unwrap();
        let (mut app, _commands) = App::headless(
            crate::paths::AppDirs::under(directory.path()),
            crate::settings::Settings::default(),
        );
        let now = crate::util::now();
        let saved = "12025550101@s.whatsapp.net";
        let unsaved = "12025550102@s.whatsapp.net";
        let unnamed = "12025550103@s.whatsapp.net";
        let own = "me@s.whatsapp.net";
        let post = |sender, name: Option<&str>| {
            let mut post = status(sender, sender, now, false);
            post.sender_name = name.map(str::to_owned);
            post
        };
        app.statuses = vec![
            post(saved, Some("Profile name")),
            post(unsaved, Some("Visitor")),
            post(unnamed, None),
            post(own, Some("My profile")),
        ];
        let contact = |id: &str, name: Option<&str>| Contact {
            id: id.into(),
            full_name: name.map(str::to_owned),
            push_name: Some("Profile name".into()),
            saved: name.is_some(),
            ..Contact::default()
        };
        for entry in [
            contact(saved, Some("Saved name")),
            contact(unsaved, None),
            contact(unnamed, Some("   ")),
            contact(own, Some("Own address-book name")),
        ] {
            app.contacts.insert(entry.id.clone(), entry);
        }

        let title = |app: &App, sender| {
            groups_for_app(app)
                .into_iter()
                .find(|group| group.sender == sender)
                .unwrap()
                .title(Locale::English)
        };
        assert_eq!(title(&app, saved), "Saved name");
        assert_eq!(title(&app, unsaved), "Visitor");
        assert_eq!(title(&app, unnamed), "12025550103");
        assert_eq!(title(&app, own), "My status");

        app.contacts
            .insert(saved.into(), contact(saved, Some("New name")));
        assert_eq!(title(&app, saved), "New name");
        assert_eq!(app.statuses[0].sender_name.as_deref(), Some("Profile name"));
    }

    #[test]
    fn close_friends_draft_makes_its_list() {
        let mut draft = StatusAudience {
            mode: StatusAudienceMode::CloseFriends,
            ..Default::default()
        };
        draft_people(&mut draft)
            .unwrap()
            .push("ada@s.whatsapp.net".into());
        assert_eq!(
            draft.close_friends().unwrap().members,
            ["ada@s.whatsapp.net"]
        );
        assert_eq!(
            audience_label(Locale::English, Some(&draft)),
            "Close friends (1)"
        );
    }

    #[test]
    fn contain_rect_keeps_the_posts_aspect_and_fills_one_side() {
        use super::contain_rect;
        use egui::{Rect, Vec2, pos2, vec2};
        // A portrait status (9:16) in a landscape card: full height,
        // centred, aspect untouched — the gepeng regression was this
        // rect receiving a cover-cropped slice instead of the picture.
        let card = Rect::from_min_size(pos2(10.0, 20.0), vec2(770.0, 480.0));
        let fitted = contain_rect(vec2(720.0, 1280.0), card);
        assert!((fitted.height() - card.height()).abs() < 1e-4);
        assert!((fitted.width() / fitted.height() - 720.0 / 1280.0).abs() < 1e-6);
        assert!((fitted.center() - card.center()).length() < 1e-4);
        assert!(card.contains_rect(fitted));

        // A landscape post fills the width instead.
        let fitted = contain_rect(vec2(1920.0, 1080.0), card);
        assert!((fitted.width() - card.width()).abs() < 1e-4);
        assert!((fitted.width() / fitted.height() - 1920.0 / 1080.0).abs() < 1e-6);
        assert!(card.contains_rect(fitted));

        // Unknown size falls back to the card rather than collapsing.
        assert_eq!(contain_rect(Vec2::ZERO, card), card);
    }

    #[test]
    fn groups_drop_posts_past_their_24_hours() {
        let now = crate::util::now();
        let statuses = vec![
            status("fresh", "ada@s.whatsapp.net", now - 60, false),
            status(
                "expired",
                "bob@s.whatsapp.net",
                now - STATUS_LIFE_SECS - 1,
                false,
            ),
        ];
        let groups = grouped(&statuses);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].statuses[0].id, "fresh");
    }
}
