//! WhatsApp Statuses ("Estados"): left-pane grouped contact list with segmented
//! rings and right-pane interactive story viewer with media playback & saving.

use std::path::Path;

use egui::{
    Align, Align2, Color32, CornerRadius, Frame, Layout, Margin, Rect, Sense, Stroke, Vec2, pos2,
    vec2,
};

use crate::app::{App, StatusGroup};
use crate::i18n::{gettext, ngettext};
use crate::model::{Action, Content, Page, StatusItem};
use crate::theme::{self, Icon, Palette};
use crate::ui::conversation::{VideoControls, thumbnail_uri, video_controls};
use crate::ui::widgets;

/// Default auto-advance duration (seconds) for text and ready image statuses.
const STORY_DURATION_SECS: f32 = 6.0;

/// Left sidebar list of status updates: My status, Recent updates, and Viewed updates.
pub fn list(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let (mine, recent, viewed) = app.status_groups();
    if mine.is_none() && recent.is_empty() && viewed.is_empty() {
        let (title, body) = if !app.status_search.trim().is_empty() {
            (
                gettext(app.locale, "No matching statuses"),
                gettext(app.locale, "Try a different contact name or number."),
            )
        } else {
            (
                gettext(app.locale, "No status updates"),
                gettext(
                    app.locale,
                    "Status updates from your contacts appear here for 24 hours.",
                ),
            )
        };
        Frame::new()
            .inner_margin(Margin::symmetric(24, 0))
            .show(ui, |ui| {
                widgets::empty_state(ui, &palette, Icon::Status, title.as_ref(), body.as_ref());
            });
        return;
    }

    let mut actions = Vec::new();
    egui::ScrollArea::vertical()
        .id_salt("statuses-list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            if let Some(mine) = mine {
                section_heading(ui, &palette, gettext(app.locale, "My status").as_ref());
                status_row(app, ui, &mine, &mut actions);
            }
            if !recent.is_empty() {
                section_heading(ui, &palette, gettext(app.locale, "Recent updates").as_ref());
                for group in &recent {
                    status_row(app, ui, group, &mut actions);
                }
            }
            if !viewed.is_empty() {
                section_heading(ui, &palette, gettext(app.locale, "Viewed updates").as_ref());
                for group in &viewed {
                    status_row(app, ui, group, &mut actions);
                }
            }
            ui.add_space(12.0);
        });
    app.actions.extend(actions);
}

fn section_heading(ui: &mut egui::Ui, palette: &Palette, title: &str) {
    ui.add_space(6.0);
    Frame::new()
        .inner_margin(Margin::symmetric(16, 4))
        .show(ui, |ui| {
            theme::text(ui, title, theme::semibold(12.0), palette.secondary);
        });
}

fn status_row(
    app: &mut App,
    ui: &mut egui::Ui,
    group: &StatusGroup,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let selected = app.status_contact.as_deref() == Some(group.sender.as_str());
    let row_height = 60.0;
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width() - 12.0, row_height),
        Sense::click(),
    );
    let rect = rect.translate(vec2(6.0, 0.0));
    let hovered = response.hovered();
    if ui.is_rect_visible(rect) {
        if selected {
            widgets::highlight_card(ui, &palette, rect, palette.surface_active);
        } else if hovered {
            widgets::highlight_card(ui, &palette, rect, palette.surface_hover);
        }
        let avatar_center = pos2(rect.left() + 30.0, rect.center().y);
        let ring_radius = 24.0;
        let avatar_size = 40.0;
        let picture = app.avatar(&group.sender);
        let avatar_rect = Rect::from_center_size(avatar_center, Vec2::splat(avatar_size));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(avatar_rect));
        widgets::avatar(
            &mut child,
            &palette,
            &group.name,
            &group.sender,
            avatar_size,
            picture.as_deref(),
        );
        paint_status_ring(ui.painter(), &palette, avatar_center, ring_radius, &group.items);

        let text_left = rect.left() + 62.0;
        let text_right = rect.right() - 12.0;
        let time_text = crate::util::moment_stamp(app.locale, group.latest_timestamp);
        let time_galley = ui.painter().layout_no_wrap(
            time_text,
            theme::regular(11.5),
            if group.unviewed_count > 0 {
                palette.accent
            } else {
                palette.secondary
            },
        );
        let name_max_width = (text_right - text_left - time_galley.size().x - 8.0).max(40.0);
        let title_font = if group.unviewed_count > 0 {
            theme::semibold(14.5)
        } else {
            theme::regular(14.5)
        };
        widgets::line(
            ui,
            &group.name,
            title_font,
            palette.text,
            name_max_width,
            1,
        )
        .paint(ui, pos2(text_left, rect.top() + 12.0), palette.text);
        ui.painter().galley(
            pos2(text_right - time_galley.size().x, rect.top() + 14.0),
            time_galley,
            palette.text,
        );

        let count = group.items.len();
        let subtitle = if group.unviewed_count > 0 {
            ngettext(
                app.locale,
                "{n} new update",
                "{n} new updates",
                group.unviewed_count as u32,
            )
            .replace("{n}", &group.unviewed_count.to_string())
        } else {
            ngettext(app.locale, "{n} update", "{n} updates", count as u32)
                .replace("{n}", &count.to_string())
        };
        widgets::line(
            ui,
            &subtitle,
            theme::regular(12.5),
            palette.secondary,
            (text_right - text_left).max(40.0),
            1,
        )
        .paint(ui, pos2(text_left, rect.top() + 33.0), palette.secondary);
    }
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        actions.push(Action::SelectStatusContact(group.sender.clone()));
    }
}

/// Draws WhatsApp-style segmented circular progress ring around a contact avatar.
fn paint_status_ring(
    painter: &egui::Painter,
    palette: &Palette,
    center: egui::Pos2,
    radius: f32,
    items: &[StatusItem],
) {
    let total = items.len().clamp(1, 24);
    let step = std::f32::consts::TAU / total as f32;
    let gap = if total > 1 { 0.14_f32.min(step * 0.25) } else { 0.0 };
    let start_offset = -std::f32::consts::FRAC_PI_2;
    for (idx, item) in items.iter().take(total).enumerate() {
        let a0 = start_offset + idx as f32 * step + gap * 0.5;
        let a1 = start_offset + (idx + 1) as f32 * step - gap * 0.5;
        let color = if !item.from_me && !item.viewed {
            palette.accent
        } else {
            palette.dim
        };
        let stroke = Stroke::new(2.3, color);
        let segments = ((a1 - a0).abs() * 14.0).ceil().clamp(6.0, 28.0) as usize;
        let points: Vec<egui::Pos2> = (0..=segments)
            .map(|s| {
                let t = s as f32 / segments as f32;
                let angle = a0 + (a1 - a0) * t;
                pos2(center.x + radius * angle.cos(), center.y + radius * angle.sin())
            })
            .collect();
        painter.add(egui::Shape::line(points, stroke));
    }
}

/// Central pane for Statuses: empty placeholder or interactive story viewer.
pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let Some(sender) = app.status_contact.clone() else {
        let unviewed = app.unviewed_status_contacts();
        let subtitle = if unviewed > 0 {
            ngettext(
                app.locale,
                "Select a contact on the left to view {n} unread status.",
                "Select a contact on the left to view {n} unread statuses.",
                unviewed as u32,
            )
            .replace("{n}", &unviewed.to_string())
        } else {
            gettext(app.locale, "Select a contact to view their status updates").into_owned()
        };
        widgets::empty_state(
            ui,
            &palette,
            Icon::Status,
            gettext(app.locale, "Statuses").as_ref(),
            &subtitle,
        );
        return;
    };

    let items: Vec<StatusItem> = app
        .active_statuses()
        .into_iter()
        .filter(|item| item.sender == sender)
        .cloned()
        .collect();
    if items.is_empty() {
        app.actions.push(Action::CloseStatusViewer);
        return;
    }
    let index = app.status_index.min(items.len() - 1);
    let item = items[index].clone();
    let author_name = {
        let (_, recent, viewed) = app.status_groups();
        let _ = (recent, viewed);
        if item.from_me {
            app.me_name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| app.display_name(&sender))
        } else {
            let resolved = app.display_name(&sender);
            if resolved == sender || resolved.starts_with('+') {
                item.sender_name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .map(|n| format!("~{n}"))
                    .unwrap_or(resolved)
            } else {
                resolved
            }
        }
    };

    let mut actions = Vec::new();
    let progress = compute_story_progress(app, ui.ctx(), &item, &mut actions);

    let panel_rect = ui.available_rect_before_wrap();
    ui.allocate_ui_with_layout(panel_rect.size(), Layout::top_down(Align::Min), |ui| {
        ui.set_min_size(panel_rect.size());

        // Top progress bars + header.
        Frame::new()
            .inner_margin(Margin::symmetric(18, 12))
            .show(ui, |ui| {
                progress_bars(ui, &palette, items.len(), index, progress, &mut actions);
                ui.add_space(10.0);
                story_header(app, ui, &item, &author_name, &mut actions);
            });

        // Main story stage + side prev/next arrows, plus bottom reply bar for contacts' statuses.
        let available = ui.available_rect_before_wrap();
        if available.is_positive() {
            let reply_reserve = if !item.from_me { 64.0 } else { 0.0 };
            let reply_top = (available.bottom() - reply_reserve).max(available.top() + 120.0);
            let stage_outer = Rect::from_min_max(available.min, pos2(available.max.x, reply_top));
            let stage = stage_outer.shrink2(vec2(18.0, 12.0));
            if stage.is_positive() {
                story_stage(app, ui, stage, &item, &mut actions);
                navigation_buttons(app, ui, stage, &mut actions);
            }
            if !item.from_me {
                let reply_rect = Rect::from_min_max(
                    pos2(available.left() + 18.0, reply_top + 4.0),
                    pos2(available.right() - 18.0, available.bottom() - 10.0),
                );
                if reply_rect.is_positive() {
                    reply_bar(app, ui, reply_rect, &item, &mut actions);
                }
            }
        }
    });

    app.actions.extend(actions);
}

fn compute_story_progress(
    app: &App,
    ctx: &egui::Context,
    item: &StatusItem,
    actions: &mut Vec<Action>,
) -> f32 {
    let media_ready = item
        .content
        .media()
        .is_none_or(|media| media.path.as_ref().is_some_and(|p| p.is_file()));
    let downloading = app.statuses_downloading.contains(&item.id);
    let modal_open = app.dialog.is_some()
        || app.image_preview.is_some()
        || app.show_update
        || egui::Popup::is_any_open(ctx);

    let key = App::status_media_key(&item.id);
    match &item.content {
        Content::Video { .. } => {
            if let Some(status) = app.video.status(&key) {
                app.video.saw(&key);
                let frac = status.fraction();
                if matches!(
                    status.state,
                    crate::video::State::Playing | crate::video::State::Loading
                ) {
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
                return frac;
            }
            0.0
        }
        Content::Audio { .. } => {
            let status = app.player.status(&key);
            if matches!(status.state, crate::audio::State::Playing | crate::audio::State::Loading) {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            if status.total.as_secs_f32() > 0.0 {
                (status.position.as_secs_f32() / status.total.as_secs_f32()).clamp(0.0, 1.0)
            } else {
                0.0
            }
        }
        Content::Text { .. } | Content::Image { .. } => {
            let composing_reply = !item.from_me
                && (!app.status_reply.trim().is_empty()
                    || ctx.memory(|m| m.has_focus(egui::Id::new("status-reply-field"))));
            let mut elapsed = app.status_elapsed;
            if !app.status_paused
                && !composing_reply
                && !downloading
                && media_ready
                && !modal_open
            {
                if let Some(started) = app.status_started {
                    elapsed += started.elapsed().as_secs_f32();
                }
                let frac = (elapsed / STORY_DURATION_SECS).clamp(0.0, 1.0);
                if frac >= 1.0 {
                    actions.push(Action::StepStatus(1));
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(33));
                }
                frac
            } else {
                (elapsed / STORY_DURATION_SECS).clamp(0.0, 1.0)
            }
        }
        _ => 0.0,
    }
}

fn progress_bars(
    ui: &mut egui::Ui,
    palette: &Palette,
    total: usize,
    current: usize,
    current_progress: f32,
    actions: &mut Vec<Action>,
) {
    let available = ui.available_width();
    let gap = 4.0;
    let height = 4.0;
    let hit_height = 12.0;
    let bar_w = ((available - gap * total.saturating_sub(1) as f32) / total as f32).max(8.0);
    let (row_rect, _) = ui.allocate_exact_size(vec2(available, hit_height), Sense::hover());
    for i in 0..total {
        let x0 = row_rect.left() + i as f32 * (bar_w + gap);
        let hit = Rect::from_min_size(pos2(x0, row_rect.top()), vec2(bar_w, hit_height));
        let bar = Rect::from_center_size(hit.center(), vec2(bar_w, height));
        let fill_fraction = if i < current {
            1.0
        } else if i == current {
            current_progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        ui.painter()
            .rect_filled(bar, 2.0, palette.surface_active);
        if fill_fraction > 0.0 {
            let filled = Rect::from_min_size(bar.min, vec2(bar.width() * fill_fraction, height));
            ui.painter().rect_filled(filled, 2.0, palette.accent);
        }
        let resp = ui
            .interact(hit, egui::Id::new(("status-seg", i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            actions.push(Action::SelectStatusIndex(i));
        }
    }
}

fn story_header(
    app: &mut App,
    ui: &mut egui::Ui,
    item: &StatusItem,
    author_name: &str,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let narrow = super::narrow(ui.ctx());
    let sender = item.sender.clone();
    let picture = app.avatar(&sender);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if narrow
            && theme::icon_button(
                ui,
                Icon::ArrowLeft,
                18.0,
                palette.secondary,
                palette.text,
                gettext(app.locale, "Back to statuses").as_ref(),
            )
            .clicked()
        {
            actions.push(Action::CloseStatusViewer);
        }

        let view_photo = gettext(app.locale, "View photo");
        if widgets::clickable_avatar(
            ui,
            &palette,
            author_name,
            &sender,
            38.0,
            picture.as_deref(),
            view_photo.as_ref(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(view_photo.as_ref())
        .clicked()
        {
            actions.push(Action::ViewProfilePicture {
                id: sender.clone(),
                name: author_name.to_owned(),
            });
        }

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            theme::text(ui, author_name, theme::semibold(14.5), palette.text);
            theme::text(
                ui,
                crate::util::moment_stamp(app.locale, item.timestamp),
                theme::regular(12.0),
                palette.secondary,
            );
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button(
                ui,
                Icon::X,
                18.0,
                palette.secondary,
                palette.text,
                gettext(app.locale, "Close").as_ref(),
            )
            .clicked()
            {
                actions.push(Action::CloseStatusViewer);
            }
            if !item.from_me
                && theme::icon_button(
                    ui,
                    Icon::MessageCircle,
                    18.0,
                    palette.secondary,
                    palette.text,
                    gettext(app.locale, "Open chat").as_ref(),
                )
                .clicked()
            {
                actions.push(Action::OpenChat(sender.clone()));
                actions.push(Action::Open(Page::Chats));
            }
            match &item.content {
                Content::Text { text, .. } => {
                    if theme::icon_button(
                        ui,
                        Icon::Copy,
                        18.0,
                        palette.secondary,
                        palette.text,
                        gettext(app.locale, "Copy text").as_ref(),
                    )
                    .clicked()
                    {
                        actions.push(Action::CopyText(text.clone()));
                    }
                }
                Content::Image { .. } | Content::Video { .. } | Content::Audio { .. } => {
                    if app.statuses_downloading.contains(&item.id) {
                        let (spin_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                        theme::paint_spinner(ui, spin_rect, 18.0, palette.accent);
                    } else if theme::icon_button(
                        ui,
                        Icon::Download,
                        18.0,
                        palette.secondary,
                        palette.text,
                        gettext(app.locale, "Download status").as_ref(),
                    )
                    .clicked()
                    {
                        actions.push(Action::SaveStatusMedia {
                            id: item.id.clone(),
                            suggested_name: suggested_status_filename(item, author_name),
                        });
                    }
                }
                _ => {}
            }
            let (pause_icon, pause_tip) = if app.status_paused {
                (Icon::Play, gettext(app.locale, "Play"))
            } else {
                (Icon::Pause, gettext(app.locale, "Pause"))
            };
            if theme::icon_button(
                ui,
                pause_icon,
                18.0,
                palette.secondary,
                palette.text,
                pause_tip.as_ref(),
            )
            .clicked()
            {
                actions.push(Action::ToggleStatusPause);
            }
        });
    });
}

fn story_stage(
    app: &mut App,
    ui: &mut egui::Ui,
    stage: Rect,
    item: &StatusItem,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let downloading = app.statuses_downloading.contains(&item.id);
    let error = app.statuses_errors.get(&item.id).cloned();

    match &item.content {
        Content::Text { text, .. } => {
            let bg = argb_to_color(item.background_argb.unwrap_or(0xFF1E6E4F));
            let card_size = vec2(stage.width().min(540.0), stage.height().min(600.0));
            let card = Rect::from_center_size(stage.center(), card_size);
            ui.painter().rect_filled(card, CornerRadius::same(16), bg);
            let fg = contrast_text(bg);
            let inner = card.shrink2(vec2(32.0, 28.0));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
            child.centered_and_justified(|ui| {
                widgets::selectable_rich_text(ui, text, theme::semibold(22.0), fg);
            });
        }
        Content::Image { caption, media, .. } => {
            if let Some(path) = media.path.as_ref().filter(|p| p.is_file()) {
                draw_image_stage(app, ui, stage, path, caption.as_deref(), actions);
            } else {
                draw_pending_media_stage(
                    app,
                    ui,
                    stage,
                    item,
                    false,
                    downloading,
                    error.as_deref(),
                    caption.as_deref(),
                    actions,
                );
            }
        }
        Content::Video { caption, media, .. } => {
            if let Some(path) = media.path.as_ref().filter(|p| p.is_file()) {
                draw_video_stage(app, ui, stage, item, path, caption.as_deref(), actions);
            } else {
                draw_pending_media_stage(
                    app,
                    ui,
                    stage,
                    item,
                    true,
                    downloading,
                    error.as_deref(),
                    caption.as_deref(),
                    actions,
                );
            }
        }
        Content::Audio { media, seconds, .. } => {
            let card = Rect::from_center_size(
                stage.center(),
                vec2(stage.width().min(420.0), 160.0),
            );
            ui.painter()
                .rect_filled(card, CornerRadius::same(16), palette.surface);
            let inner = card.shrink2(vec2(24.0, 20.0));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
            let key = App::status_media_key(&item.id);
            let audio_status = app.player.status(&key);
            let playing = matches!(
                audio_status.state,
                crate::audio::State::Playing | crate::audio::State::Loading
            );
            child.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 12.0;
                theme::text(
                    ui,
                    gettext(app.locale, "Voice status"),
                    theme::semibold(15.0),
                    palette.text,
                );
                if let Some(path) = media.path.as_ref().filter(|p| p.is_file()) {
                    let play_label = if playing {
                        gettext(app.locale, "Pause")
                    } else {
                        gettext(app.locale, "Play")
                    };
                    if theme::soft_button(
                        ui,
                        &palette,
                        Some(if playing { Icon::Pause } else { Icon::Play }),
                        play_label.as_ref(),
                        playing,
                    )
                    .clicked()
                    {
                        actions.push(Action::PlayVoice {
                            message: key.clone(),
                            path: path.to_path_buf(),
                        });
                    }
                    let total_secs = seconds.unwrap_or(audio_status.total.as_secs() as u32);
                    let pos_secs = audio_status.position.as_secs() as u32;
                    let time_line = format!(
                        "{} / {}",
                        crate::util::duration(pos_secs),
                        crate::util::duration(total_secs)
                    );
                    theme::text(ui, time_line, theme::regular(12.5), palette.secondary);
                } else if downloading {
                    let (spin_rect, _) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                    theme::paint_spinner(ui, spin_rect, 22.0, palette.accent);
                } else {
                    if let Some(err) = &error {
                        theme::text(ui, err, theme::regular(12.0), palette.danger);
                    }
                    if theme::soft_button(
                        ui,
                        &palette,
                        Some(Icon::Download),
                        gettext(app.locale, "Retry").as_ref(),
                        false,
                    )
                    .clicked()
                    {
                        actions.push(Action::DownloadStatusMedia(item.id.clone()));
                    }
                }
            });
        }
        _ => {}
    }
}

fn draw_image_stage(
    app: &App,
    ui: &mut egui::Ui,
    stage: Rect,
    path: &Path,
    caption: Option<&str>,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let caption_reserve = if caption.is_some() { 56.0 } else { 0.0 };
    let media_area = Rect::from_min_max(
        stage.min,
        pos2(stage.max.x, (stage.max.y - caption_reserve).max(stage.min.y + 80.0)),
    );
    let uri = crate::util::image_uri(path);
    match ui.ctx().try_load_texture(&uri, egui::TextureOptions::LINEAR, egui::SizeHint::default()) {
        Ok(egui::load::TexturePoll::Ready { texture }) => {
            let scale = (media_area.width() / texture.size.x)
                .min(media_area.height() / texture.size.y)
                .min(1.5);
            let drawn = Rect::from_center_size(media_area.center(), texture.size * scale);
            ui.painter().image(
                texture.id,
                drawn,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            let resp = ui
                .interact(drawn, egui::Id::new(("status-image", uri.as_str())), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() {
                actions.push(Action::PreviewImage {
                    path: path.to_path_buf(),
                    chat: String::new(),
                    message: String::new(),
                    card: None,
                });
            }
        }
        Ok(egui::load::TexturePoll::Pending { .. }) => {
            theme::paint_spinner(ui, media_area, 28.0, palette.accent);
        }
        Err(_) => {
            widgets::empty_state(
                ui,
                &palette,
                Icon::Image,
                gettext(app.locale, "This image could not be displayed in Supp.").as_ref(),
                "",
            );
        }
    }
    if let Some(caption) = caption {
        draw_caption_bar(ui, &palette, stage, caption);
    }
}

fn draw_video_stage(
    app: &mut App,
    ui: &mut egui::Ui,
    stage: Rect,
    item: &StatusItem,
    path: &Path,
    caption: Option<&str>,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let key = App::status_media_key(&item.id);
    let status = app.video.status(&key);
    let caption_reserve = if caption.is_some() { 56.0 } else { 0.0 };
    let media_area = Rect::from_min_max(
        stage.min,
        pos2(stage.max.x, (stage.max.y - caption_reserve).max(stage.min.y + 80.0)),
    );
    let aspect = status
        .as_ref()
        .and_then(|s| s.frame.as_ref())
        .map(|f| f.size())
        .filter(|s| s[0] > 0 && s[1] > 0)
        .map_or(vec2(16.0, 9.0), |s| vec2(s[0] as f32, s[1] as f32));
    let scale = (media_area.width() / aspect.x)
        .min(media_area.height() / aspect.y)
        .min(1.5);
    let media = Rect::from_center_size(media_area.center(), aspect * scale);
    app.video.saw(&key);
    match status.as_ref().and_then(|s| s.frame.clone()) {
        Some(frame) => {
            ui.painter().image(
                frame.id(),
                media,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            ui.painter().rect_filled(media, 10.0, palette.shadow);
            if let Some(bytes) = item.thumbnail.as_deref() {
                egui::Image::new(thumbnail_uri(ui.ctx(), "status", &item.id, bytes))
                    .fit_to_exact_size(media.size())
                    .corner_radius(10.0)
                    .paint_at(ui, media);
            }
        }
    }
    let response = ui
        .interact(media, egui::Id::new(("status-video", key.as_str())), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        actions.push(Action::PlayVideo {
            message: key.clone(),
            path: path.to_path_buf(),
        });
    }
    if let Some(status) = status.as_ref() {
        if status.frame.is_none() {
            let disc = Rect::from_center_size(media.center(), Vec2::splat(60.0));
            theme::paint_spinner(ui, disc, 26.0, palette.text);
        }
        video_controls(
            ui,
            &VideoControls {
                player: &app.video,
                locale: app.locale,
                accent: palette.accent,
                expanded: true,
            },
            &key,
            path,
            media,
            status,
            actions,
        );
    } else {
        let disc = Rect::from_center_size(media.center(), Vec2::splat(60.0));
        ui.painter().circle_filled(disc.center(), 30.0, palette.shadow);
        theme::paint_icon(ui, Icon::Play, disc, 26.0, palette.text);
    }
    if let Some(caption) = caption {
        draw_caption_bar(ui, &palette, stage, caption);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pending_media_stage(
    app: &App,
    ui: &mut egui::Ui,
    stage: Rect,
    item: &StatusItem,
    video: bool,
    downloading: bool,
    error: Option<&str>,
    caption: Option<&str>,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let card = Rect::from_center_size(stage.center(), Vec2::splat(260.0));
    if let Some(bytes) = item.thumbnail.as_deref() {
        egui::Image::new(thumbnail_uri(ui.ctx(), "status", &item.id, bytes))
            .fit_to_exact_size(card.size())
            .corner_radius(12.0)
            .paint_at(ui, card);
    } else {
        ui.painter()
            .rect_filled(card, CornerRadius::same(12), palette.surface);
        theme::paint_icon(
            ui,
            if video { Icon::Video } else { Icon::Image },
            card,
            48.0,
            palette.secondary,
        );
    }
    if downloading {
        theme::paint_spinner(ui, card, 28.0, palette.text);
    } else {
        if let Some(err) = error {
            ui.painter().text(
                pos2(stage.center().x, card.bottom() + 14.0),
                Align2::CENTER_CENTER,
                err,
                theme::regular(12.5),
                palette.danger,
            );
        }
        let btn_rect = Rect::from_center_size(
            pos2(stage.center().x, card.bottom() + 40.0),
            vec2(140.0, 32.0),
        );
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn_rect));
        child.centered_and_justified(|ui| {
            if theme::soft_button(
                ui,
                &palette,
                Some(Icon::Download),
                gettext(app.locale, if error.is_some() { "Retry" } else { "Download" }).as_ref(),
                false,
            )
            .clicked()
            {
                actions.push(Action::DownloadStatusMedia(item.id.clone()));
            }
        });
    }
    if let Some(caption) = caption {
        draw_caption_bar(ui, &palette, stage, caption);
    }
}

fn draw_caption_bar(ui: &mut egui::Ui, palette: &Palette, stage: Rect, caption: &str) {
    let bar = Rect::from_min_max(
        pos2(stage.left() + 48.0, stage.bottom() - 48.0),
        pos2(stage.right() - 48.0, stage.bottom() - 4.0),
    );
    ui.painter()
        .rect_filled(bar, CornerRadius::same(8), palette.shadow);
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bar.shrink2(vec2(12.0, 6.0))));
    child.centered_and_justified(|ui| {
        theme::paragraph(ui, caption, theme::regular(13.5), Color32::WHITE);
    });
}

fn navigation_buttons(
    app: &App,
    ui: &mut egui::Ui,
    stage: Rect,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let prev_rect = Rect::from_center_size(pos2(stage.left() + 22.0, stage.center().y), Vec2::splat(36.0));
    let next_rect = Rect::from_center_size(pos2(stage.right() - 22.0, stage.center().y), Vec2::splat(36.0));
    let mut paint_nav = |rect: Rect, icon: Icon, step: i8, label: &str| {
        let resp = ui
            .interact(rect, egui::Id::new(("status-nav", step)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(label);
        let fill = if resp.hovered() {
            palette.surface_active
        } else {
            palette.surface
        };
        ui.painter().circle_filled(rect.center(), 18.0, fill);
        theme::paint_icon(ui, icon, rect, 18.0, palette.text);
        if resp.clicked() {
            actions.push(Action::StepStatus(step));
        }
    };
    paint_nav(
        prev_rect,
        Icon::ChevronLeft,
        -1,
        gettext(app.locale, "Previous status").as_ref(),
    );
    paint_nav(
        next_rect,
        Icon::ChevronRight,
        1,
        gettext(app.locale, "Next status").as_ref(),
    );
}

fn reply_bar(
    app: &mut App,
    ui: &mut egui::Ui,
    rect: Rect,
    item: &StatusItem,
    actions: &mut Vec<Action>,
) {
    let palette = app.palette;
    let locale = app.locale;
    let bar_rect = Rect::from_center_size(
        rect.center(),
        vec2(rect.width().min(540.0), rect.height().min(44.0)),
    );
    ui.painter().rect(
        bar_rect,
        CornerRadius::same(22),
        palette.surface,
        Stroke::new(1.0, palette.surface_active),
        egui::StrokeKind::Inside,
    );
    let id = egui::Id::new("status-reply-field");
    let btn_size = 32.0;
    let btn_rect = Rect::from_center_size(
        pos2(bar_rect.right() - 6.0 - btn_size * 0.5, bar_rect.center().y),
        Vec2::splat(btn_size),
    );
    let font = theme::regular(14.0);
    let format = egui::TextFormat::simple(font.clone(), palette.text);
    let probe = crate::bidi::layout_field(ui, "H", &format, f32::INFINITY);
    let line_height = probe.size().y;
    let middle = widgets::cap_middle(&probe).unwrap_or(line_height / 2.0);
    let top = fastframe_text::snap_to_pixels(
        bar_rect.center().y - middle,
        ui.ctx().pixels_per_point(),
    );
    let field_left = bar_rect.left() + 16.0;
    let field_right = (btn_rect.left() - 8.0).max(field_left + 60.0);
    let field_rect = Rect::from_min_max(
        pos2(field_left, top),
        pos2(field_right, top + line_height),
    );
    let click_rect = Rect::from_min_max(
        bar_rect.min,
        pos2((btn_rect.left() - 4.0).max(bar_rect.left() + 60.0), bar_rect.max.y),
    );
    let pill = ui
        .interact(click_rect, id.with("pill"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::Text);
    if pill.clicked() {
        ui.memory_mut(|memory| memory.request_focus(id));
    }

    let mut text_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(field_rect)
            .layout(Layout::left_to_right(Align::Min)),
    );
    let mut layouter = |ui: &egui::Ui, buffer: &dyn egui::TextBuffer, wrap: f32| {
        crate::bidi::layout_field(ui, buffer.as_str(), &format, wrap)
    };
    let align = if crate::bidi::base_rtl(&app.status_reply) {
        Align::RIGHT
    } else {
        Align::LEFT
    };
    let text_resp = text_ui.add(
        egui::TextEdit::singleline(&mut app.status_reply)
            .id(id)
            .font(font.clone())
            .frame(Frame::NONE)
            .margin(Margin::ZERO)
            .text_color(palette.text)
            .hint_text(
                egui::RichText::new(gettext(locale, "Reply to status...").as_ref())
                    .color(palette.dim)
                    .font(font),
            )
            .desired_width(field_rect.width())
            .horizontal_align(align)
            .layouter(&mut layouter),
    );

    let can_send = !app.status_reply.trim().is_empty();
    let send_resp = ui
        .interact(btn_rect, egui::Id::new("status-reply-send"), Sense::click())
        .on_hover_cursor(if can_send {
            egui::CursorIcon::PointingHand
        } else {
            egui::CursorIcon::Default
        })
        .on_hover_text(gettext(locale, "Send").as_ref());
    let btn_fill = if !can_send {
        palette.surface_active
    } else if send_resp.hovered() {
        palette.accent_hover
    } else {
        palette.accent
    };
    let icon_color = if can_send {
        Color32::WHITE
    } else {
        palette.secondary
    };
    ui.painter()
        .circle_filled(btn_rect.center(), btn_size * 0.5, btn_fill);
    theme::paint_icon(ui, Icon::Send, btn_rect, 16.0, icon_color);

    let enter_submitted =
        text_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    if can_send && ((send_resp.clicked()) || enter_submitted) {
        actions.push(Action::ReplyToStatus {
            sender: item.sender.clone(),
            status_id: item.id.clone(),
            text: app.status_reply.clone(),
        });
    }
}

fn suggested_status_filename(item: &StatusItem, author: &str) -> String {
    let safe_author: String = author
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = safe_author.trim();
    let prefix = if base.is_empty() { "status" } else { base };
    let ext = item
        .content
        .media()
        .and_then(|media| media.path.as_ref())
        .and_then(|path| path.extension())
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .unwrap_or(match &item.content {
            Content::Video { .. } => "mp4",
            Content::Audio { .. } => "ogg",
            _ => "jpg",
        });
    format!("{prefix}-{}.{ext}", item.timestamp)
}

fn argb_to_color(argb: u32) -> Color32 {
    let r = ((argb >> 16) & 0xFF) as u8;
    let g = ((argb >> 8) & 0xFF) as u8;
    let b = (argb & 0xFF) as u8;
    Color32::from_rgb(r, g, b)
}

fn contrast_text(bg: Color32) -> Color32 {
    let luminance = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if luminance > 175.0 {
        Color32::from_rgb(20, 20, 20)
    } else {
        Color32::WHITE
    }
}
