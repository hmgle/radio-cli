use super::styles::{Role, style};
use super::{
    state::{App, Focus, Mode, ScrollExtent, Source},
    worker::{PageStatus, View},
};
use crate::model::Station;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct DetailsCache {
    text: String,
    width: usize,
    field_mode: bool,
    lines: Vec<Line<'static>>,
    #[cfg(test)]
    pub rebuilds: usize,
}

impl DetailsCache {
    fn get(&mut self, text: &str, width: usize, field_mode: bool) -> &[Line<'static>] {
        if self.text != text || self.width != width || self.field_mode != field_mode {
            self.lines = if field_mode {
                field_lines(text, width)
            } else {
                wrapped_lines(text, width.min(usize::from(u16::MAX)) as u16)
            };
            self.text = text.into();
            self.width = width;
            self.field_mode = field_mode;
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
        }
        &self.lines
    }

    fn lines(&mut self, text: &str, width: usize) -> &[Line<'static>] {
        self.get(text, width, true)
    }

    fn wrapped(&mut self, text: &str, width: usize) -> &[Line<'static>] {
        self.get(text, width, false)
    }
}

struct CachedCueLines {
    segment: crate::speech::Segment,
    key: String,
    tr_rev: u64,
    sep_lines: Vec<Line<'static>>,
    lines: Vec<(bool, Line<'static>)>,
}

#[derive(Default)]
pub(super) struct SubtitleCache {
    timeline: Option<(u64, String)>,
    history: std::sync::Arc<std::collections::VecDeque<crate::speech::Segment>>,
    width: u16,
    tr_mode: crate::config::SubtitleTranslationMode,
    tr_revision: u64,
    cues: Vec<CachedCueLines>,
    starts: Vec<usize>,
    total_lines: usize,
    #[cfg(test)]
    pub wrapped: usize,
}

impl SubtitleCache {
    fn cue_at(&self, line_idx: usize) -> Option<(usize, usize)> {
        if self.starts.is_empty() || line_idx >= self.total_lines {
            return None;
        }
        let i = self
            .starts
            .partition_point(|&st| st <= line_idx)
            .saturating_sub(1);
        Some((i, line_idx.saturating_sub(self.starts[i])))
    }

    fn visible_slice(&self, scroll: usize, height: usize) -> Vec<(usize, bool, Line<'static>)> {
        if height == 0 || scroll >= self.total_lines || self.cues.is_empty() {
            return Vec::new();
        }
        let start_cue = self
            .starts
            .partition_point(|&st| st <= scroll)
            .saturating_sub(1);
        let end_line = (scroll + height).min(self.total_lines);
        let mut out = Vec::with_capacity(end_line - scroll);
        for (i, cue) in self.cues.iter().enumerate().skip(start_cue) {
            let base = self.starts[i];
            if base >= end_line {
                break;
            }
            let cue_total = cue.lines.len() + 1; // +1 trailing blank line
            let rel_start = scroll.saturating_sub(base);
            let rel_end = (end_line - base).min(cue_total);
            for rel in rel_start..rel_end {
                if let Some((is_tr, line)) = cue.lines.get(rel) {
                    out.push((i, *is_tr, line.clone()));
                } else {
                    out.push((i, false, Line::raw("")));
                }
            }
        }
        out
    }
}

#[derive(Default)]
pub(super) struct SubtitleHistoryCache {
    timeline: Option<(u64, String)>,
    history: std::sync::Arc<std::collections::VecDeque<crate::speech::Segment>>,
    width: u16,
    locale: Option<crate::messages::Locale>,
    tr_mode: crate::config::SubtitleTranslationMode,
    tr_revision: u64,
    cues: Vec<CachedCueLines>,
    starts: Vec<usize>,
    total_lines: usize,
}

fn format_cue_lines(
    prefix: &str,
    original: &str,
    translated: Option<&str>,
    mode: crate::config::SubtitleTranslationMode,
    width: u16,
) -> Vec<(bool, Line<'static>)> {
    use crate::config::SubtitleTranslationMode;
    let indent = " ".repeat(prefix.width().min(16));
    match mode {
        SubtitleTranslationMode::Off => {
            let text = format!("{prefix}{original}");
            subtitle_lines(&text, width)
                .into_iter()
                .map(|l| (false, l))
                .collect()
        }
        SubtitleTranslationMode::Translated => {
            let shown = translated
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(original);
            let text = format!("{prefix}{shown}");
            let is_tr = translated.is_some_and(|t| !t.trim().is_empty());
            subtitle_lines(&text, width)
                .into_iter()
                .map(|l| (is_tr, l))
                .collect()
        }
        SubtitleTranslationMode::Bilingual => {
            let mut out: Vec<(bool, Line<'static>)> =
                subtitle_lines(&format!("{prefix}{original}"), width)
                    .into_iter()
                    .map(|l| (false, l))
                    .collect();
            if let Some(tr) = translated
                .map(str::trim)
                .filter(|t| !t.is_empty() && *t != original.trim())
            {
                out.extend(
                    subtitle_lines(&format!("{indent}{tr}"), width)
                        .into_iter()
                        .map(|l| (true, l)),
                );
            }
            out
        }
    }
}

fn subtitle_translation_badge(tr: &crate::translate::TranslationSnapshot) -> Option<String> {
    use crate::{config::SubtitleTranslationMode, translate::TranslationStatus};
    if tr.mode == SubtitleTranslationMode::Off {
        return None;
    }
    match &tr.status {
        TranslationStatus::Idle => None,
        TranslationStatus::Loading => Some(
            crate::t!("translate_status_loading", "pack" => tr.pack.map_or("auto", |p| p.label())),
        ),
        TranslationStatus::Translating => Some(crate::t!(
            "translate_status_progress",
            "pack" => tr.pack.map_or("auto", |p| p.label()),
            "done" => tr.translated_count,
            "total" => tr.total_count
        )),
        TranslationStatus::Done => Some(
            crate::t!("translate_status_done", "pack" => tr.pack.map_or("auto", |p| p.label())),
        ),
        TranslationStatus::ModelMissing(pack) => {
            Some(crate::t!("translate_status_model_missing", "id" => pack.as_str()))
        }
        TranslationStatus::Unsupported => Some(crate::t!("translate_status_unsupported").into()),
        TranslationStatus::Busy => Some(crate::t!("translate_status_busy").into()),
        TranslationStatus::Failed(detail) => {
            Some(crate::t!("translate_status_failed", "detail" => detail))
        }
    }
}

fn subtitle_status_message(subtitles: &crate::speech::Snapshot) -> String {
    match subtitle_translation_badge(&subtitles.translation) {
        Some(badge) => format!("{} · {badge}", subtitles.message),
        None => subtitles.message.clone(),
    }
}

impl SubtitleHistoryCache {
    fn cue_at(&self, line_idx: usize) -> Option<(usize, usize)> {
        if self.starts.is_empty() || line_idx >= self.total_lines {
            return None;
        }
        let i = self
            .starts
            .partition_point(|&st| st <= line_idx)
            .saturating_sub(1);
        Some((i, line_idx.saturating_sub(self.starts[i])))
    }

    fn visible_slice(
        &self,
        scroll: usize,
        height: usize,
    ) -> Vec<(Option<usize>, bool, Line<'static>)> {
        if height == 0 || scroll >= self.total_lines || self.cues.is_empty() {
            return Vec::new();
        }
        // `starts[i]` is the first content line of cue `i`; its separator (if any) sits right above it.
        let mut start_cue = self
            .starts
            .partition_point(|&st| st <= scroll)
            .saturating_sub(1);
        while start_cue > 0
            && self.starts[start_cue].saturating_sub(self.cues[start_cue].sep_lines.len()) > scroll
        {
            start_cue -= 1;
        }
        let end_line = (scroll + height).min(self.total_lines);
        let mut out = Vec::with_capacity(end_line - scroll);
        for (i, cue) in self.cues.iter().enumerate().skip(start_cue) {
            let block_base = self.starts[i].saturating_sub(cue.sep_lines.len());
            if block_base >= end_line {
                break;
            }
            let sep_len = cue.sep_lines.len();
            let block_len = sep_len + cue.lines.len();
            let rel_start = scroll.saturating_sub(block_base);
            let rel_end = (end_line - block_base).min(block_len);
            for rel in rel_start..rel_end {
                if rel < sep_len {
                    out.push((None, false, cue.sep_lines[rel].clone()));
                } else {
                    let (is_tr, line) = &cue.lines[rel - sep_len];
                    out.push((Some(i), *is_tr, line.clone()));
                }
            }
        }
        out
    }

    fn sync(
        &mut self,
        subtitles: &crate::speech::Snapshot,
        width: u16,
        follow: bool,
        scroll: &mut u16,
    ) {
        let history = &subtitles.history;
        let translation = &subtitles.translation;
        let locale = Some(crate::messages::locale());
        let replaced = self.timeline != subtitles.timeline;
        let same_layout = !replaced
            && self.width == width
            && self.locale == locale
            && self.tr_mode == translation.mode;
        let same_history = std::sync::Arc::ptr_eq(&self.history, history);
        if same_layout
            && same_history
            && (translation.mode == crate::config::SubtitleTranslationMode::Off
                || self.tr_revision == translation.revision)
        {
            return;
        }

        let reading = if !follow && !replaced {
            self.cue_at(usize::from(*scroll))
                .and_then(|(i, off)| self.history.get(i).cloned().map(|seg| (seg, off)))
        } else {
            None
        };

        let use_tr = translation.mode != crate::config::SubtitleTranslationMode::Off;
        let entries_guard = use_tr.then(|| translation.entries.read());
        let mut first_dirty = history.len();

        if same_layout && same_history && self.cues.len() == history.len() {
            // Fast path: translation batch updated only a few cues; reuse precomputed keys in-place.
            for (i, cue) in self.cues.iter_mut().enumerate() {
                let (tr_rev, tr_text) = entries_guard
                    .as_ref()
                    .and_then(|g| g.get(&cue.key))
                    .map_or((0, None), |(rev, txt)| (*rev, Some(txt.as_str())));
                if cue.tr_rev == tr_rev {
                    continue;
                }
                if i < first_dirty {
                    first_dirty = i;
                }
                let prefix = format!(
                    "[{}:{:02}–{}:{:02}] ",
                    cue.segment.start_ms / 60000,
                    cue.segment.start_ms / 1000 % 60,
                    cue.segment.end_ms / 60000,
                    cue.segment.end_ms / 1000 % 60,
                );
                cue.tr_rev = tr_rev;
                cue.lines =
                    format_cue_lines(&prefix, &cue.segment.text, tr_text, translation.mode, width);
            }
        } else {
            let old_cues = std::mem::take(&mut self.cues);
            let mut old_iter = old_cues.into_iter();
            let mut next_cues = Vec::with_capacity(history.len());
            let mut same_prefix = same_layout;
            let mut prev_epoch: Option<u64> = None;

            for (i, segment) in history.iter().enumerate() {
                let prev = if same_layout { old_iter.next() } else { None };
                let need_sep = prev_epoch.is_some_and(|old| old != segment.epoch);
                prev_epoch = Some(segment.epoch);

                let reused_key = prev
                    .as_ref()
                    .filter(|c| c.segment == *segment)
                    .map(|c| c.key.clone());
                let key = if use_tr {
                    reused_key.unwrap_or_else(|| {
                        crate::translate::cue_key(segment.start_ms, segment.end_ms, &segment.text)
                    })
                } else {
                    reused_key.unwrap_or_default()
                };
                let (tr_rev, tr_text) = entries_guard
                    .as_ref()
                    .and_then(|g| g.get(&key))
                    .map_or((0, None), |(rev, txt)| (*rev, Some(txt.as_str())));

                if let Some(cached) = prev
                    && cached.segment == *segment
                    && cached.tr_rev == tr_rev
                    && cached.sep_lines.is_empty() != need_sep
                {
                    next_cues.push(cached);
                    continue;
                }
                if same_prefix {
                    first_dirty = i;
                    same_prefix = false;
                }
                let sep_lines = if need_sep {
                    wrapped_lines(
                        &format!("\n── {} ──", crate::t!("subtitle_interrupted")),
                        width,
                    )
                } else {
                    Vec::new()
                };
                let prefix = format!(
                    "[{}:{:02}–{}:{:02}] ",
                    segment.start_ms / 60000,
                    segment.start_ms / 1000 % 60,
                    segment.end_ms / 60000,
                    segment.end_ms / 1000 % 60,
                );
                let lines =
                    format_cue_lines(&prefix, &segment.text, tr_text, translation.mode, width);
                next_cues.push(CachedCueLines {
                    segment: segment.clone(),
                    key,
                    tr_rev,
                    sep_lines,
                    lines,
                });
            }
            if same_prefix && next_cues.len() < self.starts.len() {
                first_dirty = next_cues.len();
            }
            if !same_layout {
                first_dirty = 0;
            }
            self.cues = next_cues;
        }
        drop(entries_guard);

        let rebuild_from = if same_layout {
            first_dirty.min(self.starts.len())
        } else {
            0
        };
        let mut running = if rebuild_from == 0 {
            0
        } else {
            self.starts[rebuild_from - 1] + self.cues[rebuild_from - 1].lines.len()
        };
        self.starts.truncate(rebuild_from);
        for cue in self.cues.iter().skip(rebuild_from) {
            running += cue.sep_lines.len();
            self.starts.push(running);
            running += cue.lines.len();
        }
        self.total_lines = running;
        self.timeline = subtitles.timeline.clone();
        self.width = width;
        self.locale = locale;
        self.tr_mode = translation.mode;
        self.tr_revision = translation.revision;
        self.history = std::sync::Arc::clone(history);

        if let Some((cue, offset)) = reading {
            let i = self
                .history
                .iter()
                .position(|s| s == &cue)
                .unwrap_or_else(|| {
                    if subtitles.timed {
                        self.history.partition_point(|s| s.start_ms < cue.start_ms)
                    } else {
                        self.history
                            .iter()
                            .position(|s| s.epoch == cue.epoch && s.start_ms >= cue.start_ms)
                            .unwrap_or(self.history.len())
                    }
                    .min(self.history.len().saturating_sub(1))
                });
            if let Some(&from) = self.starts.get(i) {
                let end = from + self.cues.get(i).map_or(1, |c| c.lines.len().max(1));
                let anchored = from + offset.min(end.saturating_sub(from + 1));
                *scroll = anchored.min(usize::from(u16::MAX)) as u16;
            }
        }
    }
}

fn subtitle_anchor(subtitles: &crate::speech::Snapshot) -> usize {
    subtitles
        .current
        .first()
        .copied()
        .or(subtitles.anchor)
        .unwrap_or(0)
}

fn episode_progress(episode: &crate::podcast::Episode, speed: f64) -> String {
    format!(
        "{} / {} · {:.2}×",
        super::display::duration(episode.position_ms),
        episode
            .observed_duration_ms
            .or(episode.duration_ms)
            .map(super::display::duration)
            .unwrap_or_else(|| "?".into()),
        speed
    )
}

pub(super) fn subtitle_details_visible(app: &App, view: &View) -> bool {
    view.subtitles.enabled && app.subtitle_details && !app.inspect_info
}

fn subtitle_manual_reading(app: &App, view: &View) -> bool {
    subtitle_details_visible(app, view)
        && !app.subtitle_details_follow
        && app.subtitle_cache.borrow().timeline == view.subtitles.timeline
}

fn subtitle_lines(text: &str, width: u16) -> Vec<Line<'static>> {
    text.lines()
        .flat_map(|line| {
            super::text::wrap_words(line, usize::from(width))
                .into_iter()
                .map(|s| Line::raw(s.to_owned()))
        })
        .collect()
}

fn render_subtitle_details(frame: &mut Frame, app: &mut App, view: &View) {
    let rect = app.rects[Focus::Details.index()];
    let block = panel(
        app.theme,
        if subtitle_manual_reading(app, view) {
            crate::t!("subtitle_panel_manual_title")
        } else {
            crate::t!("subtitle_panel_title")
        }
        .into(),
        app.focus == Focus::Details,
    );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let title = view.status.station.as_ref().map_or("", |s| s.name.as_str());
    let status_msg = subtitle_status_message(&view.subtitles);
    let heading = if title.is_empty() {
        status_msg
    } else {
        format!("{}\n{}", crate::clean_text(title), status_msg)
    };
    let heading_lines = subtitle_lines(&heading, inner.width);
    let heading_height = heading_lines.len().min(3).min(usize::from(inner.height)) as u16;
    frame.render_widget(
        Paragraph::new(heading_lines).style(style(app.theme, Role::Muted)),
        Rect {
            height: heading_height,
            ..inner
        },
    );
    let body = Rect {
        y: inner.y + heading_height,
        height: inner.height - heading_height,
        ..inner
    };
    let mut cache = app.subtitle_cache.borrow_mut();
    let tr = &view.subtitles.translation;
    let replaced = cache.timeline != view.subtitles.timeline;
    let same_history = std::sync::Arc::ptr_eq(&cache.history, &view.subtitles.history);
    let tr_changed = cache.tr_mode != tr.mode
        || (tr.mode != crate::config::SubtitleTranslationMode::Off
            && cache.tr_revision != tr.revision);
    if !same_history || cache.width != inner.width || replaced || tr_changed {
        let reading = if !app.subtitle_details_follow && !replaced {
            cache
                .cue_at(app.subtitle_scroll)
                .and_then(|(i, off)| cache.history.get(i).cloned().map(|seg| (seg, off)))
        } else {
            None
        };
        if replaced {
            app.subtitle_details_follow = true;
            app.subtitle_scroll = 0;
        }
        let same_layout = cache.width == inner.width && !replaced && cache.tr_mode == tr.mode;
        let use_tr = tr.mode != crate::config::SubtitleTranslationMode::Off;
        let entries_guard = use_tr.then(|| tr.entries.read());
        let mut first_dirty = view.subtitles.history.len();

        if same_layout && same_history && cache.cues.len() == view.subtitles.history.len() {
            // Fast path: translation batch updated only a few cues; reuse precomputed keys in-place.
            #[cfg(test)]
            let mut wrapped_delta = 0usize;
            for (i, cue) in cache.cues.iter_mut().enumerate() {
                let (tr_rev, tr_text) = entries_guard
                    .as_ref()
                    .and_then(|g| g.get(&cue.key))
                    .map_or((0, None), |(rev, txt)| (*rev, Some(txt.as_str())));
                if cue.tr_rev == tr_rev {
                    continue;
                }
                if i < first_dirty {
                    first_dirty = i;
                }
                #[cfg(test)]
                {
                    wrapped_delta += 1;
                }
                let prefix = format!(
                    "[{}:{:02}] ",
                    cue.segment.start_ms / 60000,
                    cue.segment.start_ms / 1000 % 60
                );
                cue.tr_rev = tr_rev;
                cue.lines =
                    format_cue_lines(&prefix, &cue.segment.text, tr_text, tr.mode, inner.width);
            }
            #[cfg(test)]
            {
                cache.wrapped += wrapped_delta;
            }
        } else {
            let old_cues = std::mem::take(&mut cache.cues);
            let mut old_iter = old_cues.into_iter();
            let mut next_cues = Vec::with_capacity(view.subtitles.history.len());
            let mut same_prefix = same_layout;

            for (i, s) in view.subtitles.history.iter().enumerate() {
                let prev = if same_layout { old_iter.next() } else { None };
                let reused_key = prev
                    .as_ref()
                    .filter(|c| c.segment == *s)
                    .map(|c| c.key.clone());
                let key = if use_tr {
                    reused_key
                        .unwrap_or_else(|| crate::translate::cue_key(s.start_ms, s.end_ms, &s.text))
                } else {
                    reused_key.unwrap_or_default()
                };
                let (tr_rev, tr_text) = entries_guard
                    .as_ref()
                    .and_then(|g| g.get(&key))
                    .map_or((0, None), |(rev, txt)| (*rev, Some(txt.as_str())));
                if let Some(cached) = prev
                    && cached.segment == *s
                    && cached.tr_rev == tr_rev
                {
                    next_cues.push(cached);
                    continue;
                }
                if same_prefix {
                    first_dirty = i;
                    same_prefix = false;
                }
                #[cfg(test)]
                {
                    cache.wrapped += 1;
                }
                let prefix = format!("[{}:{:02}] ", s.start_ms / 60000, s.start_ms / 1000 % 60);
                let lines = format_cue_lines(&prefix, &s.text, tr_text, tr.mode, inner.width);
                next_cues.push(CachedCueLines {
                    segment: s.clone(),
                    key,
                    tr_rev,
                    sep_lines: Vec::new(),
                    lines,
                });
            }
            if same_prefix && next_cues.len() < cache.starts.len() {
                first_dirty = next_cues.len();
            }
            if !same_layout {
                first_dirty = 0;
            }
            cache.cues = next_cues;
        }
        drop(entries_guard);

        let rebuild_from = if same_layout {
            first_dirty.min(cache.starts.len())
        } else {
            0
        };
        let mut running = if rebuild_from == 0 {
            0
        } else {
            cache.starts[rebuild_from - 1] + cache.cues[rebuild_from - 1].lines.len() + 1
        };
        {
            let SubtitleCache { cues, starts, .. } = &mut *cache;
            starts.truncate(rebuild_from);
            for cue in cues.iter().skip(rebuild_from) {
                starts.push(running);
                running += cue.lines.len() + 1;
            }
        }
        cache.total_lines = running;
        cache.history = view.subtitles.history.clone();
        cache.timeline = view.subtitles.timeline.clone();
        cache.width = inner.width;
        cache.tr_mode = tr.mode;
        cache.tr_revision = tr.revision;

        if let Some((cue, offset)) = reading {
            // Preserve the top cue and its wrapped-line offset when earlier
            // cues arrive or receive translations. Text edits fall back to the
            // same audio position.
            let i = cache
                .history
                .iter()
                .position(|s| s == &cue)
                .unwrap_or_else(|| {
                    if view.subtitles.timed {
                        cache.history.partition_point(|s| s.start_ms < cue.start_ms)
                    } else {
                        cache
                            .history
                            .iter()
                            .position(|s| s.epoch == cue.epoch && s.start_ms >= cue.start_ms)
                            .unwrap_or(cache.history.len())
                    }
                    .min(cache.history.len().saturating_sub(1))
                });
            let from = cache.starts.get(i).copied().unwrap_or(0);
            let end = cache
                .starts
                .get(i + 1)
                .copied()
                .unwrap_or(cache.total_lines);
            app.subtitle_scroll = from + offset.min(end.saturating_sub(from + 1));
        }
    }
    if cache.total_lines == 0 {
        if !view.subtitles.timed {
            frame.render_widget(
                Paragraph::new(crate::t!("subtitle_empty")).wrap(Wrap { trim: false }),
                body,
            );
        }
        return;
    }
    let max_scroll = cache.total_lines.saturating_sub(usize::from(body.height));
    if app.subtitle_details_follow {
        if view.subtitles.timed {
            let index = subtitle_anchor(&view.subtitles);
            app.subtitle_scroll = cache
                .starts
                .get(index)
                .copied()
                .unwrap_or(0)
                .saturating_sub(2)
                .min(max_scroll);
        } else {
            app.subtitle_scroll = max_scroll;
        }
    } else {
        app.subtitle_scroll = app.subtitle_scroll.min(max_scroll);
    }
    let lines = cache
        .visible_slice(app.subtitle_scroll, usize::from(body.height))
        .into_iter()
        .map(|(i, is_tr, line)| {
            let current = if view.subtitles.timed {
                view.subtitles.current.contains(&i)
            } else {
                i + 1 == view.subtitles.history.len()
            };
            line.style(if current {
                if is_tr && tr.mode == crate::config::SubtitleTranslationMode::Bilingual {
                    style(app.theme, Role::Focus)
                } else {
                    style(app.theme, Role::Focus).add_modifier(Modifier::BOLD)
                }
            } else {
                style(app.theme, Role::Muted)
            })
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
}

fn panel(theme: crate::config::Theme, title: String, active: bool) -> Block<'static> {
    Block::default()
        .title(if active {
            format!(" ▶ {title} ")
        } else {
            format!(" {title} ")
        })
        .borders(Borders::ALL)
        .border_type(if active {
            BorderType::Thick
        } else {
            BorderType::Rounded
        })
        .border_style(if active {
            style(theme, Role::Focus).add_modifier(Modifier::BOLD)
        } else {
            style(theme, Role::Border)
        })
        .title_style(if active {
            style(theme, Role::Focus).add_modifier(Modifier::BOLD)
        } else {
            style(theme, Role::Muted)
        })
}
fn bitrate(station: &Station) -> String {
    if station.bitrate == 0 {
        crate::t!("bitrate_unknown").into()
    } else {
        format!("{} kbps", station.bitrate)
    }
}
fn codec(station: &Station) -> String {
    if station.codec.is_empty() || station.codec.eq_ignore_ascii_case("unknown") {
        crate::t!("codec_unknown").into()
    } else {
        crate::clean_text(&station.codec)
    }
}
fn value(text: &str) -> String {
    if text.trim().is_empty() {
        crate::t!("value_unknown").into()
    } else {
        crate::clean_text(text)
    }
}

pub(super) use super::display::fit;

fn shortcut_line(text: &str, theme: crate::config::Theme) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, segment) in text.split(" · ").enumerate() {
        if index > 0 {
            spans.push(Span::raw(" · "));
        }
        if segment.contains('`') {
            let mut current = String::new();
            let mut marked = false;
            for character in segment.chars() {
                match character {
                    '`' => {
                        if marked {
                            spans.push(Span::styled(
                                std::mem::take(&mut current),
                                style(theme, Role::Shortcut),
                            ));
                        } else if !current.is_empty() {
                            spans.push(Span::raw(std::mem::take(&mut current)));
                        }
                        marked = !marked;
                    }
                    _ => current.push(character),
                }
            }
            if !current.is_empty() {
                spans.push(Span::raw(current));
            }
            continue;
        }
        match segment.split_once(' ') {
            Some((shortcut, description)) => {
                spans.push(Span::styled(
                    shortcut.to_owned(),
                    style(theme, Role::Shortcut),
                ));
                if !description.is_empty() {
                    spans.push(Span::raw(format!(" {description}")));
                }
            }
            None => spans.push(Span::styled(
                segment.to_owned(),
                style(theme, Role::Shortcut),
            )),
        }
    }
    Line::from(spans)
}

pub(super) fn draw(frame: &mut Frame, app: &mut App, view: &View) {
    let area = frame.area();
    frame
        .buffer_mut()
        .set_style(area, super::styles::base(app.theme));
    draw_content(frame, app, view);
}

struct ScreenLayout {
    rects: [Rect; 6],
    bottom: Rect,
    shared: bool,
    task_main: bool,
}
fn screen_layout(
    area: Rect,
    focus: Focus,
    task_active: bool,
    subtitle_height: u16,
) -> ScreenLayout {
    // All regions must agree on whether there is room for side-by-side panels.
    let tall = area.height >= 20;
    let side_by_side = area.width >= 100 && tall;
    let area = Rect {
        height: area.height.saturating_sub(subtitle_height),
        ..area
    };
    let mut rects = [Rect::default(); 6];
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(if side_by_side { 5 } else { 4 }),
            Constraint::Min(3),
            Constraint::Length(if tall && (task_active || focus == Focus::Activity) {
                4
            } else {
                1
            }),
            Constraint::Length(3),
        ])
        .split(area);
    rects[Focus::Player.index()] = vertical[0];
    rects[Focus::Activity.index()] = vertical[2];
    if side_by_side {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(18),
                Constraint::Percentage(48),
                Constraint::Min(25),
            ])
            .split(vertical[1]);
        rects[Focus::Sources.index()] = columns[0];
        rects[Focus::List.index()] = columns[1];
        rects[Focus::Details.index()] = columns[2];
    } else {
        let sources = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(vertical[1]);
        rects[Focus::Sources.index()] = sources[0];
        // Narrow screens devote the content region to the list; 3 opens details.
        rects[Focus::List.index()] = sources[1];
        rects[Focus::Details.index()] = sources[1];
    }
    let task_main = !tall && focus == Focus::Activity;
    if task_main {
        rects[Focus::Activity.index()] = rects[Focus::List.index()];
        rects[Focus::List.index()] = Rect::default();
        rects[Focus::Details.index()] = Rect::default();
    }
    ScreenLayout {
        rects,
        bottom: vertical[3],
        shared: !side_by_side,
        task_main,
    }
}

fn station_row(
    station: &Station,
    marker: Option<(&'static str, Style)>,
    width: u16,
) -> Line<'static> {
    // Metadata is optional; retain this many cells for the station name first.
    const MIN_NAME_CELLS: usize = 16;
    let width = usize::from(width);
    let suffix = if station.active {
        ""
    } else {
        crate::t!("station_inactive_short")
    };
    let mut available = width.saturating_sub(3 + suffix.width());
    let mut metadata = String::new();
    for field in [
        format!(" [{}]", fit(&station.countrycode, 2)),
        format!(" {}", bitrate(station)),
        format!(" {}", codec(station)),
    ] {
        if available >= MIN_NAME_CELLS + field.width() {
            available -= field.width();
            metadata.push_str(&field);
        }
    }
    let (glyph, style) = marker.unwrap_or((" ", Style::default()));
    Line::from(vec![
        Span::styled(glyph, style),
        Span::raw(format!(
            "{} {}{}{}",
            if station.favorite { "★" } else { " " },
            fit(&station.name, available),
            metadata,
            suffix
        )),
    ])
}

fn draw_content(frame: &mut Frame, app: &mut App, view: &View) {
    let area = frame.area();
    app.source_rows = [Rect::default(); 8];
    app.filter_summary = Rect::default();
    app.update_size(area.width, area.height);
    if app.too_small {
        frame.render_widget(
            Paragraph::new(
                crate::t!("terminal_too_small", "width" => area.width, "height" => area.height),
            ),
            area,
        );
        return;
    }
    let subtitle_height = u16::from(view.subtitles.enabled);
    let mut layout = screen_layout(area, app.focus, view.task_active, subtitle_height);
    if app.source == Source::Explore && !layout.task_main {
        if layout.shared {
            layout.rects[Focus::Map.index()] = layout.rects[Focus::List.index()];
        } else {
            let list = layout.rects[Focus::List.index()];
            let details = layout.rects[Focus::Details.index()];
            let central = Rect::new(list.x, list.y, details.right() - list.x, list.height);
            let columns =
                Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
                    .split(central);
            layout.rects[Focus::Map.index()] = columns[0];
            layout.rects[Focus::Details.index()] = columns[0];
            layout.rects[Focus::List.index()] = columns[1];
        }
    }
    if subtitle_height > 0 {
        let message = subtitle_status_message(&view.subtitles);
        let status = if subtitle_manual_reading(app, view) {
            let hint = crate::t!("subtitle_manual_hint");
            if view.subtitles.failed {
                format!("{message} · {hint}")
            } else {
                format!("{hint} · {message}")
            }
        } else {
            format!("{message} · {}", crate::t!("subtitle_panel_hint"))
        };
        frame.render_widget(
            Paragraph::new(status).style(style(app.theme, Role::Muted)),
            Rect::new(area.x, layout.bottom.y, area.width, 1),
        );
    }
    let layout = ScreenLayout {
        bottom: Rect {
            y: layout.bottom.y + subtitle_height,
            ..layout.bottom
        },
        ..layout
    };
    app.set_rects(layout.rects);
    let normal = app.mode == Mode::Normal
        && !app.help
        && app.filter_edit.is_none()
        && app.confirmation.is_none()
        && app.podcast_menu.is_none();
    let focused = app.focus;
    let active = |focus| normal && focused == focus;
    let detail_width = (usize::from(area.width) / 4).clamp(12, 40);
    let playing = {
        let state = &view.status.playback_state;
        let status = super::display::playback_status(state, detail_width);
        if matches!(state, crate::engine::PlaybackState::Failed { .. }) {
            format!("{status} · ?")
        } else {
            status
        }
    };
    let recording = super::display::recording_header(&view.status, detail_width);
    let volume = format!(
        "{}%{}",
        view.status.volume,
        if view.status.muted {
            crate::t!("player_muted")
        } else {
            ""
        }
    );
    let opened_episode = view.opened_index.is_some();
    let player_text = if layout.shared {
        let width = usize::from(area.width.saturating_sub(2));
        let state = format!(" · {playing}");
        let volume = if width >= 60 {
            format!(" · {volume}")
        } else {
            String::new()
        };
        let name = view
            .status
            .station
            .as_ref()
            .map(|s| value(&s.name))
            .unwrap_or_else(|| crate::t!("player_idle").into());
        let first = format!(
            "{}{}{}",
            fit(&name, width.saturating_sub(state.width() + volume.width())).trim_end(),
            state,
            volume
        );
        let recording = if width < 60
            && matches!(
                view.status.recording_state,
                crate::engine::RecordingState::Idle
            ) {
            if view.status.muted {
                crate::t!("player_muted").into()
            } else {
                String::new()
            }
        } else {
            format!(
                " · {}",
                fit(&recording, width.saturating_sub(19)).trim_end()
            )
        };
        let title = if let Some(e) = &view.status.episode {
            episode_progress(e, view.status.speed)
        } else if view.status.title.is_empty() {
            crate::t!("player_no_title").into()
        } else {
            value(&view.status.title)
        };
        format!(
            "{first}\n{}{}",
            fit(&title, width.saturating_sub(recording.width())).trim_end(),
            recording
        )
    } else if let Some(e) = &view.status.episode {
        format!(
            "{}\n{}\n{}",
            crate::t!("podcast_player", "state" => playing, "title" => crate::clean_text(view.status.station.as_ref().map(|s| s.name.as_str()).unwrap_or(&e.title)), "volume" => volume),
            episode_progress(e, view.status.speed),
            format_args!(
                "{} · {}{}",
                crate::t!("podcast_current_hint"),
                if view.status.podcast_auto_next {
                    crate::t!("podcast_auto_on")
                } else {
                    crate::t!("podcast_auto_off")
                },
                view.status
                    .sleep_remaining
                    .map(|n| if n == u64::MAX {
                        format!(" · {}", crate::t!("podcast_sleep_end"))
                    } else {
                        format!(" · ⏱ {}s", n)
                    })
                    .unwrap_or_default()
            )
        )
    } else if opened_episode {
        crate::t!("podcast_player", "state" => playing, "title" => view.status.station.as_ref().map_or("", |s| &s.name), "volume" => volume)
    } else if let Some(station) = &view.status.station {
        crate::t!(
            "player_station",
            "state" => playing,
            "name" => super::text::fit(
                &value(&station.name),
                usize::from(area.width.saturating_sub(40))
            )
            .trim_end(),
            "volume" => volume,
            "recording" => recording,
            "codec" => codec(station),
            "bitrate" => bitrate(station),
            "country" => value(&station.countrycode),
            "language" => value(&station.language),
            "title" => if view.status.title.is_empty() {
                crate::t!("player_no_title").into()
            } else {
                value(&view.status.title)
            }
        )
    } else {
        crate::t!("player_idle_panel", "volume" => volume, "recording" => recording)
    };
    frame.render_widget(
        Paragraph::new(player_text).block(panel(
            app.theme,
            if opened_episode {
                crate::t!("player_episode_panel")
            } else {
                crate::t!("player_panel")
            }
            .into(),
            active(Focus::Player),
        )),
        app.rects[Focus::Player.index()],
    );

    let source_rect = app.rects[Focus::Sources.index()];
    frame.render_widget(
        panel(
            app.theme,
            crate::t!("sources_panel").into(),
            active(Focus::Sources),
        ),
        source_rect,
    );
    let inner = source_rect.inner(ratatui::layout::Margin::new(1, 1));
    let vertical_sources = source_rect.height >= 7;
    let columns = (!vertical_sources).then(|| {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Ratio(1, 8); 8])
            .split(inner)
    });
    for source in Source::ALL {
        let rect = if vertical_sources {
            if source.index() as u16 >= inner.height {
                continue;
            }
            Rect::new(inner.x, inner.y + source.index() as u16, inner.width, 1)
        } else {
            columns.as_ref().unwrap()[source.index()]
        };
        app.source_rows[source.index()] = rect;
        let selected = app.source == source;
        let text = if vertical_sources {
            format!("{} {}", if selected { "›" } else { " " }, source.label())
        } else {
            format!(
                "{}{}",
                if selected { ">" } else { " " },
                source.short_label()
            )
        };
        frame.render_widget(
            Paragraph::new(text).style(if selected {
                style(app.theme, Role::Focus).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            }),
            rect,
        );
    }
    if vertical_sources && inner.height > 9 {
        let source_keys = crate::t!("sources_keys")
            .split('\n')
            .map(|line| shortcut_line(line, app.theme))
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(source_keys).style(style(app.theme, Role::Border)),
            Rect::new(inner.x, inner.y + 9, inner.width, inner.height - 9),
        );
    }
    let explore = app.source == Source::Explore;
    if explore
        && !layout.task_main
        && app.focus != Focus::Details
        && (!layout.shared || app.focus != Focus::List || app.map.chooser)
    {
        let map_image = view.map_image.as_ref().filter(|i| {
            i.revision == view.geo_revision
                && app
                    .map
                    .submitted
                    .as_ref()
                    .is_some_and(|(request, revision)| {
                        request == &i.request && *revision == view.geo_revision
                    })
        });
        super::map::draw(
            frame,
            &mut app.map,
            map_image,
            view.map_error.as_deref(),
            app.rects[Focus::Map.index()],
            active(Focus::Map),
            app.theme,
        );
    } else {
        app.map.area = Rect::default();
    }
    let show_details = !layout.task_main
        && (if explore {
            app.focus == Focus::Details
        } else {
            !layout.shared || app.focus == Focus::Details
        });
    if !layout.task_main
        && (!layout.shared
            || (app.focus != Focus::Details
                && (!explore || (app.focus == Focus::List && !app.map.chooser))))
    {
        let collection_label = app
            .podcast_collection
            .as_ref()
            .map(|q| match q.view.as_str() {
                "inbox" => crate::t!("podcast_inbox"),
                "continue" => crate::t!("podcast_continue"),
                "history" => crate::t!("podcast_history"),
                "saved" => crate::t!("podcast_saved"),
                _ => crate::t!("podcast_all"),
            });
        let opened_feed = view
            .opened_feed
            .as_deref()
            .filter(|_| app.showing_opened_feed());
        let source_label = if let Some(feed) = opened_feed {
            &feed.title
        } else if app.source.is_podcast() && !view.podcast_feed_title.is_empty() {
            &view.podcast_feed_title
        } else if let Some(label) = collection_label {
            label
        } else if app.filter.geo == Some(crate::geo::GeoFilter::Missing) {
            crate::t!("explore_missing")
        } else {
            app.source.label()
        };
        let source_label = crate::clean_text(source_label);
        let title = crate::t!(
            "list_title",
            "prefix" => if layout.shared { crate::t!("list_shared") } else { "2" },
            "source" => source_label,
            "count" => app.length(view),
            "total" => if let Some(feed) = opened_feed { feed.items.len() } else if app.source.is_podcast(){view.podcast_total} else if app.source == Source::Recordings {
                view.recordings_total
            } else {
                view.total
            },
            "page" => (app.filter.offset / app.filter.limit.max(1)).saturating_add(1)
        );
        let items: Vec<ListItem> = if app.source.is_podcast() {
            app.podcast_items(view)
                .iter()
                .map(|i| {
                    let current =
                        (i.opened_index.is_some() && i.opened_index == view.opened_index)
                            || view.status.episode.as_ref().is_some_and(|e| {
                                match i.kind.as_str() {
                                    "feed" => e.feed_id == i.id,
                                    "url" => i.local_feed_id.as_deref() == Some(&e.feed_id),
                                    "episode" | "download" => e.id == i.id,
                                    _ => false,
                                }
                            });
                    let marker = super::display::playback_glyph(&view.status.playback_state)
                        .filter(|_| current);
                    let playing_style =
                        super::display::playback_tone(&view.status.playback_state).style(app.theme);
                    let width = usize::from(app.rects[Focus::List.index()].width.saturating_sub(6));
                    let meta = if width >= 35 && !i.meta.is_empty() {
                        format!(
                            " · {}",
                            fit(&i.meta, (width / 2).min(i.meta.width())).trim_end()
                        )
                    } else {
                        String::new()
                    };
                    let title = format!(
                        "{}{}",
                        if app.podcast_selected.contains(&i.id) {
                            "☑ "
                        } else {
                            ""
                        },
                        crate::clean_text(&i.title)
                    );
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("{} ", marker.unwrap_or(" ")), playing_style),
                        Span::styled(
                            fit(&title, width.saturating_sub(meta.width()))
                                .trim_end()
                                .to_owned(),
                            if marker.is_some() {
                                playing_style.add_modifier(Modifier::BOLD)
                            } else {
                                Style::default()
                            },
                        ),
                        Span::styled(meta, style(app.theme, Role::Muted)),
                    ]))
                })
                .collect()
        } else if app.source == Source::Recordings {
            view.recordings_for(&app.filter)
                .iter()
                .map(|r| {
                    let width = usize::from(app.rects[Focus::List.index()].width.saturating_sub(4));
                    let status = format!(
                        " · {}{}",
                        super::display::recording_status(&r.status),
                        if r.reconnects > 0 {
                            format!(" · {}", crate::t!("recording_gap_marker"))
                        } else {
                            String::new()
                        }
                    );
                    let path = if width >= 70 {
                        format!(" · {}", fit(&r.path, 24).trim_end())
                    } else {
                        String::new()
                    };
                    let name = fit(
                        &r.station_name,
                        width.saturating_sub(status.width() + path.width()),
                    );
                    ListItem::new(format!("{name}{status}{path}"))
                })
                .collect()
        } else {
            let state = &view.status.playback_state;
            let marker = super::display::playback_glyph(state)
                .map(|glyph| (glyph, super::display::playback_tone(state).style(app.theme)));
            view.stations_for(&app.filter)
                .iter()
                .map(|s| {
                    let current = view
                        .status
                        .station
                        .as_ref()
                        .is_some_and(|now| now.stationuuid == s.stationuuid);
                    ListItem::new(station_row(
                        s,
                        marker.filter(|_| current),
                        app.rects[Focus::List.index()].width.saturating_sub(4),
                    ))
                })
                .collect()
        };
        let rect = app.rects[Focus::List.index()];
        if items.is_empty() {
            frame.render_widget(
                Paragraph::new(
                    match if app.source.is_podcast(){if view.podcast_browse {PageStatus::Loading}else{PageStatus::Ready}}else{view.page_status(&app.filter)} {
                        PageStatus::Failed(error) => crate::t!("page_failed", "detail" => fit(&super::display::diagnostic(error), usize::from(rect.width.saturating_sub(2))).trim_end()),
                        PageStatus::Loading => crate::t!("page_loading").into(),
                        PageStatus::Ready => empty_hint(app).into(),
                    },
                )
                .wrap(Wrap { trim: true })
                .block(panel(app.theme, title, active(Focus::List))),
                rect,
            );
        } else {
            frame.render_stateful_widget(
                List::new(items)
                    .block(panel(app.theme, title, active(Focus::List)))
                    .highlight_style(if active(Focus::List) {
                        style(app.theme, Role::Selected).add_modifier(Modifier::BOLD)
                    } else {
                        style(app.theme, Role::Muted).add_modifier(Modifier::BOLD)
                    })
                    .highlight_symbol(if active(Focus::List) { "› " } else { "· " }),
                rect,
                &mut app.list,
            );
        }
    }
    if show_details && subtitle_details_visible(app, view) {
        render_subtitle_details(frame, app, view);
    } else if show_details {
        let text = if let Some(episode) = view.status.episode.as_ref().filter(|_| {
            view.status.playing()
                && view.subtitles.enabled
                && !app.subtitle_details
                && !app.inspect_info
        }) {
            format!(
                "{}\n{}\n{}\n{}\n{}",
                crate::t!("podcast_menu_current"),
                crate::clean_text(&episode.title),
                super::display::diagnostic(&episode.description),
                crate::clean_text(&episode.url),
                crate::t!("podcast_current_hint")
            )
        } else if app.source.is_podcast() {
            app.podcast_items(view)
                .get(app.list.selected().unwrap_or(0))
                .map(|i| {
                    format!(
                        "{}\n{}\n{}\n{}",
                        crate::clean_text(&i.title),
                        super::display::diagnostic(&i.description),
                        crate::clean_text(&i.url),
                        crate::t!("podcast_hint")
                    )
                })
                .unwrap_or_else(|| crate::t!("podcast_empty").into())
        } else if app.source == Source::Recordings && !app.inspect_info {
            view.recordings_for(&app.filter).get(app.list.selected().unwrap_or(0)).map(|r| {
                crate::t!(
                    "recording_details",
                    "name" => value(&r.station_name),
                    "status" => super::display::recording_status(&r.status),
                    "codec" => r.codec,
                    "container" => r.container,
                    "duration" => r.media_duration_ms
                        .map(super::display::duration)
                        .unwrap_or_else(|| crate::t!("value_unknown").into()),
                    "size" => super::display::size(r.size_bytes),
                    "started" => r.started_at,
                    "stopped" => super::display::recording_stop_time(&r.status, r.stopped_at.as_deref()),
                    "uuid" => r.stationuuid,
                    "url" => crate::clean_text(&r.source_url_resolved),
                    "path" => crate::clean_text(&r.path),
                    "reconnects" => if r.reconnects > 0 {
                        format!("{}\n", crate::t!("recording_reconnected", "count" => r.reconnects))
                    } else {
                        String::new()
                    },
                    "error" => r.error.as_deref().map(|error| if app.recording_error_expanded {
                        super::display::diagnostic(error)
                    } else {
                        crate::t!("recording_expand_error", "detail" => super::display::diagnostic(error).lines().next().unwrap_or(""))
                    }).unwrap_or_default()
                )
            }).unwrap_or_else(|| crate::t!("no_recording_records").into())
        } else if app.inspect_info && view.inspected_request != app.info_request {
            crate::t!("details_loading").into()
        } else if app.inspect_info && view.inspected_error.is_some() {
            // Keep line breaks while removing credentials and terminal controls.
            super::display::diagnostic(view.inspected_error.as_deref().unwrap())
        } else if let Some(station) = if app.inspect_info {
            view.inspected.as_ref()
        } else {
            app.selected(view)
        } {
            station_details(app, station, view)
        } else {
            crate::t!("details_empty").into()
        };
        let image =
            super::artwork::image(app, view, area).map(|(image, rect)| (image.clone(), rect));
        let text_rect = app.rects[Focus::Details.index()];
        let block = panel(
            app.theme,
            if view.subtitles.enabled {
                crate::t!("subtitle_info_title").into()
            } else if layout.shared {
                crate::t!("details_shared").into()
            } else {
                crate::t!("details_panel").into()
            },
            active(Focus::Details),
        );
        let lines = if super::artwork::station(app, view).is_some() {
            app.details_cache
                .borrow_mut()
                .lines(&text, usize::from(text_rect.width.saturating_sub(2).max(1)))
                .to_vec()
        } else {
            app.details_cache
                .borrow_mut()
                .wrapped(&text, usize::from(text_rect.width.saturating_sub(2).max(1)))
                .to_vec()
        };
        frame.render_widget(
            scroll_lines(lines, text_rect, &mut app.details_scroll)
                .0
                .block(block),
            text_rect,
        );
        if let Some((image, rect)) = image {
            super::artwork::render(frame, &image, rect);
        }
    }
    let task = if view.task.is_empty() {
        view.catalog_note.clone()
    } else {
        format!("{} · {}", view.task, view.catalog_note)
    };
    let task = if view.podcast_task.is_empty() {
        task
    } else {
        format!("{} · {}", task, view.podcast_task)
    };
    let rect = app.rects[Focus::Activity.index()];
    let visible = usize::from(rect.height.saturating_sub(3));
    app.anchor_activity(
        view.logs_revision.max(view.logs.len() as u64),
        view.logs.len(),
        visible,
    );
    let end = view
        .logs
        .len()
        .saturating_sub(usize::from(app.activity_scroll));
    let start = end.saturating_sub(visible);
    let mut logs = vec![Line::from(Span::styled(
        crate::clean_text(&super::display::diagnostic(&task)),
        style(
            app.theme,
            if view.task_active {
                Role::Warning
            } else {
                Role::Muted
            },
        ),
    ))];
    logs.extend(
        view.logs
            .iter()
            .skip(start)
            .take(end - start)
            .map(|line| Line::from(super::display::diagnostic(line))),
    );
    if rect.height == 1 {
        frame.render_widget(
            Paragraph::new(format!(
                "5 {} · {}",
                crate::clean_text(&super::display::diagnostic(&task)),
                crate::clean_text(&super::display::diagnostic(&view.status.message))
            )),
            rect,
        );
    } else {
        frame.render_widget(
            Paragraph::new(logs).block(panel(
                app.theme,
                format!(
                    "{}{}{}",
                    crate::t!("activity_panel"),
                    if app.activity_new > 0 {
                        crate::t!("activity_new", "count" => app.activity_new)
                    } else {
                        String::new()
                    },
                    if app.activity_removed {
                        crate::t!("activity_removed")
                    } else {
                        ""
                    }
                ),
                active(Focus::Activity),
            )),
            rect,
        );
    }

    let bottom = layout.bottom;
    if app.mode != Mode::Normal {
        let label = if app.mode == Mode::Command {
            crate::t!("mode_command")
        } else {
            crate::t!("mode_search")
        };
        let input = Rect::new(bottom.x, bottom.y, bottom.width, 1);
        let (input_width, cursor_start) = input_geometry(label, input.width);
        let (text, cursor) = input_window(&app.editor.text, app.editor.cursor, input_width);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!("{label} "),
                    style(app.theme, Role::Warning).add_modifier(Modifier::BOLD),
                ),
                Span::raw(text),
            ])),
            input,
        );
        frame.set_cursor_position((input.x + cursor_start + cursor, input.y));
        let hint = if let Some((_, title)) = &app.podcast_input_target {
            Line::raw(crate::t!("podcast_import_for", "title" => crate::clean_text(title)))
        } else if app.message.is_empty() {
            let text = if app.mode == Mode::Command {
                crate::t!("command_keys")
            } else {
                crate::t!("search_keys")
            };
            shortcut_line(text, app.theme)
        } else {
            Line::raw(super::display::diagnostic(&app.message))
        };
        frame.render_widget(
            Paragraph::new(hint)
                .style(style(app.theme, Role::Warning))
                .wrap(Wrap { trim: true }),
            Rect::new(bottom.x, bottom.y + 1, bottom.width, 2),
        );
    } else {
        let filter = if app.source == Source::Recordings {
            crate::t!("recordings_no_filters").into()
        } else if app.source.is_podcast() {
            let options = app.podcast_collection.clone().unwrap_or_default();
            format!(
                "/{}  {} · {}{}",
                crate::clean_text(&app.filter.query),
                options.status,
                options.sort,
                if options.downloaded {
                    format!(" · {}", crate::t!("podcast_download_complete"))
                } else {
                    String::new()
                }
            )
        } else {
            crate::clean_text(&format!(
                "/{}  {} {} {} ≥{}k",
                crate::clean_text(&app.filter.query),
                app.filter
                    .country
                    .as_deref()
                    .unwrap_or(crate::t!("all_countries")),
                app.filter
                    .language
                    .as_deref()
                    .unwrap_or(crate::t!("all_languages")),
                app.filter.tag.as_deref().unwrap_or(crate::t!("all_tags")),
                app.filter.min_bitrate
            ))
        };
        let context = if app.source.is_podcast()
            && app.focus == Focus::List
            && view
                .podcast_page
                .as_ref()
                .is_some_and(super::podcast::is_transient)
        {
            crate::t!("podcast_directory_hint")
        } else if view.status.episode.is_some() && view.status.playing() {
            crate::t!("podcast_current_hint")
        } else {
            context_hint(app.source, app.focus)
        };
        // A modal owns the keyboard, so the bar names it instead of the panel behind it.
        let (mode_label, modal_keys) = if app.podcast_menu.is_some() {
            (
                crate::t!("podcast_menu_title").into(),
                Some(crate::t!("podcast_menu_keys").into()),
            )
        } else if app.confirmation.is_some() {
            (
                crate::t!("mode_confirm").to_owned(),
                Some(crate::t!("confirm_keys").to_owned()),
            )
        } else if app.help {
            (
                crate::t!("mode_help").to_owned(),
                Some(
                    if app.help_content.is_some() {
                        crate::t!("help_keys_more")
                    } else {
                        crate::t!("help_keys")
                    }
                    .to_owned(),
                ),
            )
        } else if app.filter_edit.is_some() {
            (
                crate::t!("mode_filters").to_owned(),
                Some(format!(
                    "{} · {}",
                    crate::t!("filter_keys_edit"),
                    crate::t!("filter_keys_apply")
                )),
            )
        } else {
            (
                format!("{} · {}", crate::t!("mode_normal"), app.focus.label()),
                None,
            )
        };
        let badge = format!(" {mode_label} ");
        let clear_width = if app.source == Source::Recordings {
            0
        } else {
            crate::t!("clear_filters_label").width()
        };
        let filter = fit(
            &filter,
            usize::from(bottom.width).saturating_sub(badge.width() + clear_width),
        );
        let operation_failed = view.operation_error_id > app.dismissed_error;
        let wrap_notice = !operation_failed && !app.message.is_empty() && modal_keys.is_none();
        let context_line = shortcut_line(context, app.theme);
        let message = if operation_failed {
            Line::raw(crate::t!("operation_failed", "detail" => fit(&super::display::diagnostic(&view.operation_error), usize::from(bottom.width).saturating_sub(crate::t!("operation_failed", "detail" => "").width())).trim_end())
                .to_owned())
        } else if app.message.is_empty() {
            context_line
        } else {
            Line::raw(super::display::diagnostic(&app.message))
        };
        let keys = if let Some(keys) = modal_keys {
            keys
        } else if bottom.width < 80 {
            crate::t!("keys_compact").into()
        } else if app.source == Source::Recordings {
            crate::t!("keys_recordings").into()
        } else {
            crate::t!("keys_global").into()
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(badge, style(app.theme, Role::Selected)),
                Span::raw(filter),
            ])),
            Rect::new(bottom.x, bottom.y, bottom.width, 1),
        );
        // Long notices use the shortcut row too. Keep the mode/filter row fixed
        // and leave modal shortcuts visible when a dialog owns the keyboard.
        let key_line = shortcut_line(&keys, app.theme);
        let body = if wrap_notice {
            Paragraph::new(vec![message, key_line]).wrap(Wrap { trim: true })
        } else {
            Paragraph::new(vec![message, key_line])
        };
        frame.render_widget(
            body,
            Rect::new(
                bottom.x,
                bottom.y + 1,
                bottom.width,
                bottom.height.saturating_sub(1),
            ),
        );
    }
    if app.mode == Mode::Normal && app.source != Source::Recordings && !app.source.is_podcast() {
        let label = crate::t!("clear_filters_label");
        let width = label.width() as u16;
        if width <= bottom.width / 2 {
            let rect = Rect::new(bottom.right() - width, bottom.y, width, 1);
            if app.confirmation.is_none() && !app.help && app.filter_edit.is_none() {
                app.filter_summary = rect;
            }
            frame.render_widget(Paragraph::new(label), rect);
        }
    }
    if let Some((selected, values)) = &app.filter_edit {
        let rect = popup(area, 72, 18);
        clear_popup(frame, rect, app.theme);
        let names = [
            crate::t!("filter_country"),
            crate::t!("filter_language"),
            crate::t!("filter_tag"),
            crate::t!("filter_bitrate"),
        ];
        let label_width = format!("› {}: ", names[*selected]).width() as u16;
        let input_width = rect.width.saturating_sub(2 + label_width);
        let (active_visible, cursor) = input_window(
            &values[*selected],
            app.filter_input.cursor.min(values[*selected].len()),
            input_width,
        );
        let mut text = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                Line::from(Span::styled(
                    format!(
                        "{} {name}: {}",
                        if i == *selected { "›" } else { " " },
                        if i == *selected {
                            active_visible.as_str()
                        } else {
                            values[i].as_str()
                        }
                    ),
                    if i == *selected {
                        style(app.theme, Role::Warning)
                    } else {
                        Style::default()
                    },
                ))
            })
            .chain(if rect.width >= 60 {
                vec![
                    shortcut_line(
                        &format!(
                            "{} · {}",
                            crate::t!("filter_keys_edit"),
                            crate::t!("filter_keys_apply")
                        ),
                        app.theme,
                    ),
                    shortcut_line(crate::t!("filter_keys_clear"), app.theme),
                ]
            } else {
                vec![
                    shortcut_line(crate::t!("filter_keys_edit"), app.theme),
                    shortcut_line(crate::t!("filter_keys_apply"), app.theme),
                    shortcut_line(crate::t!("filter_keys_clear"), app.theme),
                ]
            })
            .chain(
                (!app.message.is_empty())
                    .then(|| Line::from(super::display::diagnostic(&app.message))),
            )
            .collect::<Vec<_>>();
        if *selected < 3 {
            let candidates = app.facet_candidates(view, *selected);
            let reserved = text.len() as u16 + 3 + u16::from(view.facets_error.is_some());
            let count = usize::from(rect.height.saturating_sub(reserved)).min(8);
            let start = app
                .facet_index
                .unwrap_or(0)
                .saturating_sub(count / 2)
                .min(candidates.len().saturating_sub(count));
            text.push(Line::from(if view.facets_loading {
                crate::t!("facets_loading")
            } else if *selected == 0 {
                crate::t!("country_facets_hint")
            } else {
                crate::t!("facets_hint")
            }));
            if let Some(error) = &view.facets_error {
                text.push(Line::from(super::display::diagnostic(error)));
            }
            text.extend(candidates.iter().enumerate().skip(start).take(count).map(
                |(index, facet)| {
                    Line::from(format!(
                        "{} {} ({})",
                        if app.facet_index == Some(index) {
                            "›"
                        } else {
                            " "
                        },
                        crate::clean_text(&if *selected == 0
                            && crate::messages::locale() == crate::messages::Locale::ZhCn
                        {
                            crate::territories::display_zh(&facet.value)
                        } else {
                            facet.value.clone()
                        }),
                        facet.count
                    ))
                },
            ));
        }
        frame.render_widget(
            Paragraph::new(text).block(panel(app.theme, crate::t!("filter_title").into(), true)),
            rect,
        );
        frame.set_cursor_position((
            rect.x + 1 + label_width + cursor,
            rect.y + 1 + *selected as u16,
        ));
    }
    if app.help {
        if app.subtitle_history && app.subtitle_follow && !view.subtitles.timed {
            app.help_scroll = u16::MAX;
        }
        let rect = popup(area, 88, area.height.saturating_sub(2));
        clear_popup(frame, rect, app.theme);
        let inner = rect.width.saturating_sub(2);
        let (paragraph, extent) = if app.subtitle_history {
            let mut cache = app.subtitle_history_cache.borrow_mut();
            cache.sync(
                &view.subtitles,
                inner,
                app.subtitle_follow,
                &mut app.help_scroll,
            );
            let anchor = subtitle_anchor(&view.subtitles);
            if view.subtitles.timed
                && app.subtitle_follow
                && let Some(&start) = cache.starts.get(anchor)
            {
                app.help_scroll = start.saturating_sub(2).min(usize::from(u16::MAX)) as u16;
            }
            if cache.total_lines == 0 {
                scroll_lines(
                    wrapped_lines(crate::t!("subtitle_empty"), inner),
                    rect,
                    &mut app.help_scroll,
                )
            } else {
                let total = cache.total_lines;
                let visible = usize::from(rect.height.saturating_sub(2));
                let extent = ScrollExtent { total, visible };
                let top = usize::from(app.help_scroll).min(extent.max());
                app.help_scroll = top.min(usize::from(u16::MAX)) as u16;
                let highlight = style(app.theme, Role::Focus).add_modifier(Modifier::BOLD);
                let tr_highlight = style(app.theme, Role::Focus);
                let tr_mode = view.subtitles.translation.mode;
                let slice: Vec<Line<'static>> = cache
                    .visible_slice(top, visible.max(1))
                    .into_iter()
                    .map(|(seg_idx, is_tr, line)| {
                        if view.subtitles.timed
                            && seg_idx.is_some_and(|i| view.subtitles.current.contains(&i))
                        {
                            if is_tr && tr_mode == crate::config::SubtitleTranslationMode::Bilingual
                            {
                                line.style(tr_highlight)
                            } else {
                                line.style(highlight)
                            }
                        } else {
                            line
                        }
                    })
                    .collect();
                (Paragraph::new(slice), extent)
            }
        } else {
            let lines = match &app.help_content {
                Some(content) => wrapped_lines(&super::display::diagnostic(content), inner),
                None => super::help::lines_in(
                    crate::messages::locale(),
                    &app.jump_binding,
                    inner,
                    app.theme,
                ),
            };
            scroll_lines(lines, rect, &mut app.help_scroll)
        };
        app.popup = extent;
        let title = if app.subtitle_history && view.subtitles.timed {
            if view.status.episode.is_some() {
                crate::t!("podcast_subtitle_history")
            } else {
                crate::t!("subtitle_synced_history")
            }
        } else {
            app.help_title.unwrap_or(crate::t!("help_title"))
        };
        let mut block = panel(app.theme, title.into(), true);
        if let Some((first, last)) = extent.span(app.help_scroll) {
            let position = format!(" {first}-{last}/{} ", extent.total);
            // The title and a border cell on each side come first; drop the
            // position rather than overlap them on narrow terminals.
            if title.width() + 4 + position.width() + 2 <= usize::from(rect.width) {
                block = block.title(Line::from(position).right_aligned());
            }
        }
        frame.render_widget(paragraph.block(block), rect);
    }
    if let Some(menu) = &mut app.podcast_menu {
        let rect = popup(area, 70, 22);
        clear_popup(frame, rect, app.theme);
        let block = panel(app.theme, crate::t!("podcast_menu_title").into(), true);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let heading = if menu.current {
            crate::t!("podcast_menu_current")
        } else {
            crate::t!("podcast_menu_selected")
        };
        let mut lines = vec![Line::raw(heading)];
        lines.extend(
            subtitle_lines(&crate::clean_text(&menu.title), inner.width)
                .into_iter()
                .take(2),
        );
        lines.push(Line::raw(""));
        menu.rows.clear();
        let labels = super::podcast::Menu::labels();
        let available = usize::from(inner.height)
            .saturating_sub(lines.len() + 1)
            .max(1);
        let start = menu.selected.saturating_sub(available - 1);
        menu.rows.resize(menu.actions.len(), Rect::default());
        for (i, action) in menu.actions.iter().enumerate().skip(start).take(available) {
            let label = labels[*action];
            menu.rows[i] = Rect::new(inner.x, inner.y + lines.len() as u16, inner.width, 1);
            lines.push(
                Line::raw(format!(
                    "{} {}",
                    i + 1,
                    if *action == 0 && !menu.current {
                        crate::t!("podcast_menu_play_show")
                    } else {
                        label
                    }
                ))
                .style(if i == menu.selected {
                    style(app.theme, Role::Focus).add_modifier(Modifier::BOLD)
                } else {
                    super::styles::base(app.theme)
                }),
            );
        }
        lines.push(Line::raw(crate::t!("podcast_menu_keys")).style(style(app.theme, Role::Muted)));
        frame.render_widget(Paragraph::new(lines), inner);
    }
    if let Some(confirmation) = &app.confirmation {
        let rect = popup(area, 72, area.height.saturating_sub(2));
        clear_popup(frame, rect, app.theme);
        let inner = rect.inner(ratatui::layout::Margin::new(1, 1));
        frame.render_widget(
            panel(app.theme, crate::t!("confirm_delete").into(), true),
            rect,
        );
        let body = format!(
            "{}\n{}\n{}\n{}",
            fit(&confirmation.summary, usize::from(inner.width)).trim_end(),
            super::display::diagnostic(&confirmation.id),
            confirmation.scope,
            super::display::diagnostic(&confirmation.error)
        );
        frame.render_widget(
            Paragraph::new(body).wrap(Wrap { trim: false }),
            Rect::new(
                inner.x,
                inner.y,
                inner.width,
                inner.height.saturating_sub(3),
            ),
        );
        frame.render_widget(
            Paragraph::new(shortcut_line(crate::t!("confirm_keys"), app.theme))
                .wrap(Wrap { trim: true }),
            Rect::new(inner.x, inner.bottom().saturating_sub(3), inner.width, 3),
        );
    }
}

fn empty_hint(app: &App) -> &'static str {
    let filtered = !app.filter.query.is_empty()
        || app.filter.country.is_some()
        || app.filter.language.is_some()
        || app.filter.tag.is_some()
        || app.filter.min_bitrate > 0;
    match app.source {
        Source::Recordings => crate::t!("empty_recordings"),
        _ if filtered => crate::t!("empty_filtered"),
        Source::Stations => crate::t!("empty_stations"),
        Source::Favorites => crate::t!("empty_favorites"),
        Source::History => crate::t!("empty_history"),
        Source::Explore => crate::t!("explore_empty"),
        Source::Podcasts | Source::PodcastDownloads | Source::PodcastQueue => {
            crate::t!("podcast_empty")
        }
    }
}

pub(super) fn station_details(app: &App, station: &Station, view: &View) -> String {
    let current = view
        .status
        .station
        .as_ref()
        .filter(|s| s.stationuuid == station.stationuuid);
    crate::t!(
        "station_details",
        "name" => value(&station.name),
        "origin" => if !app.inspect_info { crate::t!("details_origin_selected") }
            else if app.inspect_playing { crate::t!("details_origin_playing") }
            else { crate::t!("details_origin_info") },
        "context" => match current {
            Some(_) if view.status.playback_state != crate::engine::PlaybackState::Idle => {
                format!(
                    " · {}",
                    super::display::playback_status(&view.status.playback_state, 0)
                )
            }
            _ => String::new(),
        },
        "country" => value(&crate::territories::display_in(crate::messages::locale(), &station.countrycode, &station.country)),
        "language" => value(&station.language),
        "subdivision" => value(&station.state),
        "bitrate" => bitrate(station),
        "codec" => codec(station),
        "hls" => if station.hls != 0 { crate::t!("value_yes") } else { crate::t!("value_no") },
        "tags" => value(&station.tags),
        "favorite" => if station.favorite { crate::t!("value_yes") } else { crate::t!("value_no") },
        "catalog" => if station.custom {
            crate::t!("station_custom")
        } else if station.active {
            crate::t!("station_active")
        } else {
            crate::t!("station_inactive")
        },
        "uuid" => station.stationuuid,
        "url" => crate::clean_text(station.primary_url()),
        "backups" => if let Some(error) = view.backups_errors.get(&station.stationuuid) {
            super::display::diagnostic(error)
        } else {
            view.backups
                .get(&station.stationuuid)
                .map(|urls| {
                    if urls.is_empty() {
                        return crate::t!("backups_none").into();
                    }
                    urls.iter()
                        .map(|u| crate::clean_text(u))
                        .collect::<Vec<_>>()
                        .join("\n\t")
                })
                .unwrap_or_else(|| if app.backups_pending(&station.stationuuid, view.rows_revision) {
                    crate::t!("backups_loading").into()
                } else {
                    crate::t!("backups_not_requested").into()
                })
        },
        "request" => if current.is_some() {
            crate::t!("current_request_url", "url" => crate::clean_text(&view.status.source_url))
        } else {
            String::new()
        },
        "homepage" => value(&station.homepage)
    )
}

/// Structured details use tab-separated label/value pairs from the locale,
/// exactly once for painting and for reserving the artwork area.
pub(super) fn station_line_count(app: &App, station: &Station, view: &View, width: u16) -> usize {
    let content = station_details(app, station, view);
    app.details_cache
        .borrow_mut()
        .lines(&content, usize::from(width.max(1)))
        .len()
}

#[cfg(test)]
pub(super) fn station_lines(
    app: &App,
    station: &Station,
    view: &View,
    width: u16,
) -> Vec<Line<'static>> {
    let content = station_details(app, station, view);
    app.details_cache
        .borrow_mut()
        .lines(&content, usize::from(width.max(1)))
        .to_vec()
}

pub(super) fn field_lines(content: &str, width: usize) -> Vec<Line<'static>> {
    // Stack compact panels, or long labels that leave too little value space.
    const INLINE_MIN_CELLS: usize = 44;
    const MIN_VALUE_CELLS: usize = 12;
    let label_width = content
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(label, _)| super::text::width(&crate::clean_text(label)))
        .max()
        .unwrap_or(0);
    let stacked = width < INLINE_MIN_CELLS || label_width + MIN_VALUE_CELLS >= width;
    let mut result = Vec::new();
    for line in content.lines() {
        let Some((label, value)) = line.split_once('\t') else {
            let line = crate::clean_text(line);
            result.extend(
                super::text::wrap_words(&line, width)
                    .into_iter()
                    .map(|line| Line::from(line.to_owned())),
            );
            continue;
        };
        let label = crate::clean_text(label);
        let value = crate::clean_text(value);
        let indent = if stacked {
            2.min(width.saturating_sub(1))
        } else {
            label_width + 1
        };
        if stacked && !label.is_empty() {
            result.extend(
                super::text::wrap_words(&label, width)
                    .into_iter()
                    .map(|label| {
                        Line::from(Span::styled(
                            label.to_owned(),
                            Style::default().add_modifier(Modifier::BOLD),
                        ))
                    }),
            );
        }
        let available = width.saturating_sub(indent).max(1);
        let values = if value.contains("://") {
            super::text::wrap_url(&value, available)
        } else {
            super::text::wrap_words(&value, available)
        };
        for (index, value) in values.into_iter().enumerate() {
            let prefix = if !stacked && index == 0 {
                format!(
                    "{label}{}",
                    " ".repeat(indent.saturating_sub(super::text::width(&label)))
                )
            } else {
                " ".repeat(indent)
            };
            result.push(Line::from(vec![
                Span::styled(prefix, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(value.to_owned()),
            ]));
        }
    }
    result
}

/// Hard-wrap by terminal cells so long URLs remain readable and scrolling cannot
/// move beyond the last page. Lines break only between grapheme clusters.
pub(super) fn wrapped_lines(text: &str, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    for line in text.lines() {
        let line = crate::clean_text(line);
        lines.extend(
            super::text::wrap(&line, width)
                .into_iter()
                .map(|part| Line::from(part.to_owned())),
        );
    }
    lines
}

/// Scroll already wrapped lines; `rect` is the bordered block they appear in.
fn scroll_lines<'a>(
    lines: Vec<Line<'a>>,
    rect: Rect,
    scroll: &mut u16,
) -> (Paragraph<'a>, ScrollExtent) {
    let extent = ScrollExtent {
        total: lines.len(),
        visible: usize::from(rect.height.saturating_sub(2)),
    };
    *scroll = (*scroll).min(extent.max().min(usize::from(u16::MAX)) as u16);
    (Paragraph::new(lines).scroll((*scroll, 0)), extent)
}
fn popup(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width.saturating_sub(2));
    let height = height.min(area.height.saturating_sub(2));
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Render `Clear` for a popup plus the column immediately to its left.
///
/// Ratatui's buffer diff skips the trailing cell of an unchanged wide
/// character, so a left border drawn on that cell would never reach the
/// terminal. Clearing the adjacent column resets any wide character there and
/// lets the border through. The right border needs no such treatment: its left
/// neighbour always lies inside the cleared popup.
fn clear_popup(frame: &mut Frame, rect: Rect, theme: crate::config::Theme) {
    let cleared = Rect::new(
        rect.x.saturating_sub(1),
        rect.y,
        rect.width.saturating_add(1),
        rect.height,
    );
    frame.render_widget(Clear, cleared);
    frame
        .buffer_mut()
        .set_style(cleared, super::styles::base(theme));
}

pub(super) fn context_hint(source: Source, focus: Focus) -> &'static str {
    if source.is_podcast() && focus == Focus::List {
        return crate::t!("podcast_hint");
    }

    match (source, focus) {
        (_, Focus::Sources) => crate::t!("context_sources"),
        (Source::Recordings, Focus::List) => {
            crate::t!("context_recordings")
        }
        (_, Focus::List) => crate::t!("context_stations"),
        (_, Focus::Details) => crate::t!("context_details"),
        (_, Focus::Player) => crate::t!("context_player"),
        (_, Focus::Activity) => crate::t!("context_activity"),
        (_, Focus::Map) => crate::t!("context_map"),
    }
}

pub(super) fn input_geometry(label: &str, width: u16) -> (u16, u16) {
    let start = label.width().saturating_add(1).min(usize::from(width)) as u16;
    (
        width.saturating_sub(start),
        start.min(width.saturating_sub(1)),
    )
}

/// Horizontally scroll input by display cells while keeping the cursor visible.
fn input_window(text: &str, cursor: usize, width: u16) -> (String, u16) {
    let (visible, column) = super::text::window(text, cursor, usize::from(width));
    (visible.to_owned(), column as u16)
}
