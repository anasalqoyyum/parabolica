//! ReplayGain mode, preamp, peak protection settings and live source comparison.

pub mod preferences;
#[cfg(test)]
mod tests;

use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, Render, Role, SharedString, Task, TestSupportExt as _,
    Window, div, px,
};
use parabolica_domain::gain::{
    AnalysisSource, Decibels, EffectiveGainMode, GainSourceStatus, PeakMethod, PeakProtection,
    PeakProvenance, PlaybackContext, ReplayGainMode, ReplayGainSettings, ResolvedReplayGain,
};
use parabolica_replaygain::tag_mapping::ReplayGainTags;

use crate::controllers::queue::{AppSourceSummary, FileTagSummary, QueueService, SourceComparison};
use crate::ui::player::Player;

const MODES: [(ReplayGainMode, &str); 4] = [
    (ReplayGainMode::Off, "Off"),
    (ReplayGainMode::Track, "Track"),
    (ReplayGainMode::Album, "Album"),
    (
        ReplayGainMode::Auto,
        "Auto (album when ordered, track when mixed)",
    ),
];

const SOURCES: [(AnalysisSource, &str); 2] = [
    (AnalysisSource::AppLibrary, "App library"),
    (AnalysisSource::FileTags, "File tags"),
];

const PROTECTIONS: [(PeakProtection, &str); 3] = [
    (PeakProtection::Off, "Off (allow clipping)"),
    (PeakProtection::PreventClipping, "Peak-aware attenuation"),
    (PeakProtection::TruePeak, "True-peak protection"),
];

const CEILINGS: [(f32, &str); 4] = [
    (0.0, "0.0 dBFS"),
    (-0.5, "-0.5 dBFS"),
    (-1.0, "-1.0 dBFS"),
    (-2.0, "-2.0 dBFS"),
];

pub struct ReplayGainSettingsView {
    queue: QueueService,
    player: Entity<Player>,
    _poll: Task<()>,
}

impl ReplayGainSettingsView {
    pub fn new(player: Entity<Player>, cx: &mut Context<Self>) -> Self {
        let queue = player.read(cx).queue();
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            queue,
            player,
            _poll: poll,
        }
    }

    fn apply_settings(&self, mutator: impl FnOnce(&mut ReplayGainSettings)) {
        let mut next = self.queue.snapshot().replaygain_settings;
        mutator(&mut next);
        self.queue.set_replaygain(next);
    }
}

/// Compact player-bar status text when ReplayGain is enabled; `None` when `Off`.
pub(crate) fn compact_player_label(
    settings: ReplayGainSettings,
    resolved: Option<&ResolvedReplayGain>,
) -> Option<String> {
    if settings.mode == ReplayGainMode::Off {
        return None;
    }
    let Some(rg) = resolved else {
        let mode = match settings.mode {
            ReplayGainMode::Off => return None,
            ReplayGainMode::Track => "Track",
            ReplayGainMode::Album => "Album",
            ReplayGainMode::Auto => "Auto",
        };
        return Some(format!("RG {mode}"));
    };
    if rg.effective_mode == EffectiveGainMode::Off {
        return None;
    }
    let mode = match rg.effective_mode {
        EffectiveGainMode::Off => return None,
        EffectiveGainMode::Track => "Track",
        EffectiveGainMode::Album => "Album",
    };
    let detail = match &rg.status {
        GainSourceStatus::Bypassed => "Off".to_owned(),
        GainSourceStatus::NotScanned => "Not scanned".to_owned(),
        GainSourceStatus::Stale { .. } => "Stale".to_owned(),
        GainSourceStatus::Unavailable { .. } => "Unavailable".to_owned(),
        GainSourceStatus::Measured { .. } => {
            let gain = format!("{:+.1} dB", rg.gain.applied.get());
            if rg.clipping_risk {
                format!("{gain} · Clip risk")
            } else if (rg.gain.requested.get() - rg.gain.applied.get()) > 0.01 {
                format!("{gain} · Protected")
            } else {
                gain
            }
        }
    };
    Some(format!("RG {mode} · {detail}"))
}

impl Render for ReplayGainSettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.queue.snapshot();
        let settings = state.replaygain_settings;
        let stream = self.player.read(cx).output_snapshot().cloned();
        let resolved = stream.as_ref().and_then(|s| s.replaygain.as_ref());

        let mode_index = MODES
            .iter()
            .position(|(mode, _)| *mode == settings.mode)
            .unwrap_or(0);
        let source_index = SOURCES
            .iter()
            .position(|(source, _)| *source == settings.source)
            .unwrap_or(0);
        let protection_index = PROTECTIONS
            .iter()
            .position(|(protection, _)| *protection == settings.peak_protection)
            .unwrap_or(1);
        let ceiling_index = CEILINGS
            .iter()
            .enumerate()
            .min_by(|(_, (a, _)), (_, (b, _))| {
                (a - settings.ceiling_dbfs.get())
                    .abs()
                    .total_cmp(&(b - settings.ceiling_dbfs.get()).abs())
            })
            .map(|(index, _)| index)
            .unwrap_or(0);

        v_flex()
            .id("replaygain-settings")
            .test_support()
            .gap_6()
            .min_w_0()
            .when_some(state.replaygain_settings_error.clone(), |view, error| {
                view.child(warning("replaygain-settings-error", error, cx))
            })
            .when(!state.storage_available, |view| {
                view.child(warning(
                    "replaygain-storage-unavailable",
                    "ReplayGain settings cannot be saved without the library database.".to_owned(),
                    cx,
                ))
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("Playback mode"))
                    .child(
                        RadioGroup::vertical("replaygain-mode")
                            .selected_index(Some(mode_index))
                            .children(MODES.iter().map(|(_, text)| Radio::new(*text).label(*text)))
                            .on_change(cx.listener(|this, index: &usize, _, _| {
                                let mode = MODES[*index].0;
                                this.apply_settings(|s| s.mode = mode);
                            })),
                    )
                    .child(muted(
                        "replaygain-mode-note",
                        "Album mode applies one gain and one peak bound across the album. Missing or stale data plays at 0 dB plus the without-ReplayGain preamp.",
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(heading("Analysis source"))
                    .child(
                        RadioGroup::vertical("replaygain-source")
                            .selected_index(Some(source_index))
                            .children(
                                SOURCES.iter().map(|(_, text)| Radio::new(*text).label(*text)),
                            )
                            .on_change(cx.listener(|this, index: &usize, _, _| {
                                let source = SOURCES[*index].0;
                                this.apply_settings(|s| s.source = source);
                            })),
                    )
                    .child(muted(
                        "replaygain-source-note",
                        "App library and file tags stay separate. Playback never falls back silently from one source to the other.",
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(heading("Preamp"))
                    .child(self.preamp_row(
                        "preamp-with-rg",
                        "With ReplayGain data",
                        settings.preamp_with_rg,
                        true,
                        cx,
                    ))
                    .child(self.preamp_row(
                        "preamp-without-rg",
                        "Without ReplayGain data",
                        settings.preamp_without_rg,
                        false,
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(heading("Peak protection"))
                    .child(
                        RadioGroup::vertical("replaygain-protection")
                            .selected_index(Some(protection_index))
                            .children(
                                PROTECTIONS
                                    .iter()
                                    .map(|(_, text)| Radio::new(*text).label(*text)),
                            )
                            .on_change(cx.listener(|this, index: &usize, _, _| {
                                let protection = PROTECTIONS[*index].0;
                                this.apply_settings(|s| s.peak_protection = protection);
                            })),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(label("replaygain-ceiling-label", "Protection ceiling".into()))
                            .child(
                                RadioGroup::horizontal("replaygain-ceiling")
                                    .selected_index(Some(ceiling_index))
                                    .disabled(settings.peak_protection == PeakProtection::Off)
                                    .children(
                                        CEILINGS
                                            .iter()
                                            .map(|(_, text)| Radio::new(*text).label(*text)),
                                    )
                                    .on_change(cx.listener(|this, index: &usize, _, _| {
                                        let ceiling =
                                            ReplayGainSettings::clamp_ceiling(CEILINGS[*index].0);
                                        this.apply_settings(|s| s.ceiling_dbfs = ceiling);
                                    })),
                            ),
                    ),
            )
            .child(render_current_status(
                settings,
                state.replaygain_context,
                resolved,
                cx,
            ))
            .child(render_source_comparison(
                state.replaygain_comparison.as_ref(),
                cx,
            ))
    }
}

impl ReplayGainSettingsView {
    fn preamp_row(
        &self,
        id_prefix: &'static str,
        title: &'static str,
        value: Decibels,
        with_rg: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = value.get();
        let at_min = current <= ReplayGainSettings::PREAMP_MIN_DB + 0.01;
        let at_max = current >= ReplayGainSettings::PREAMP_MAX_DB - 0.01;
        let is_zero = current.abs() < 0.01;

        h_flex()
            .id(SharedString::from(format!("{id_prefix}-row")))
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(div().w(px(210.)).child(label(
                SharedString::from(format!("{id_prefix}-title")),
                title.into(),
            )))
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-dec")))
                    .label("-1 dB")
                    .accessibility_label(format!("Decrease {title} by 1 dB"))
                    .disabled(at_min)
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.apply_settings(|s| {
                            let target = if with_rg {
                                &mut s.preamp_with_rg
                            } else {
                                &mut s.preamp_without_rg
                            };
                            *target =
                                ReplayGainSettings::clamp_preamp((target.get() - 1.0).round());
                        });
                    })),
            )
            .child(
                label(
                    SharedString::from(format!("{id_prefix}-value")),
                    format!("{current:+.1} dB"),
                )
                .w(px(76.))
                .text_center()
                .font_semibold(),
            )
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-inc")))
                    .label("+1 dB")
                    .accessibility_label(format!("Increase {title} by 1 dB"))
                    .disabled(at_max)
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.apply_settings(|s| {
                            let target = if with_rg {
                                &mut s.preamp_with_rg
                            } else {
                                &mut s.preamp_without_rg
                            };
                            *target =
                                ReplayGainSettings::clamp_preamp((target.get() + 1.0).round());
                        });
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-reset")))
                    .ghost()
                    .label("Reset")
                    .accessibility_label(format!("Reset {title} to 0 dB"))
                    .disabled(is_zero)
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.apply_settings(|s| {
                            let target = if with_rg {
                                &mut s.preamp_with_rg
                            } else {
                                &mut s.preamp_without_rg
                            };
                            *target = Decibels::ZERO;
                        });
                    })),
            )
            .into_any_element()
    }
}

fn render_current_status(
    settings: ReplayGainSettings,
    context: PlaybackContext,
    resolved: Option<&ResolvedReplayGain>,
    cx: &App,
) -> AnyElement {
    let mut section = v_flex()
        .id("replaygain-current-status")
        .gap_2()
        .child(heading("Current track"));

    let context_text = match context {
        PlaybackContext::OrderedAlbum => "Ordered album",
        PlaybackContext::Mixed => "Mixed queue",
    };

    let Some(rg) = resolved else {
        return section
            .child(label(
                "rg-status-none",
                format!(
                    "No active track · Mode: {} · Context: {context_text}",
                    mode_name(settings.mode)
                ),
            ))
            .into_any_element();
    };

    let (status_text, reason) = match &rg.status {
        GainSourceStatus::Bypassed => ("Bypassed", None),
        GainSourceStatus::Measured { .. } => ("Applied", None),
        GainSourceStatus::NotScanned => ("Not scanned", None),
        GainSourceStatus::Stale { reason } => ("Stale", Some(reason.as_str())),
        GainSourceStatus::Unavailable { reason } => ("Unavailable", Some(reason.as_str())),
    };
    let source_text = match rg.source {
        AnalysisSource::AppLibrary => "App library",
        AnalysisSource::FileTags => "File tags",
    };
    let peak_text = match (rg.peak, rg.peak_provenance) {
        (Some(peak), Some(provenance)) => {
            format!("{:.6} ({})", peak.get(), provenance_name(provenance))
        }
        (Some(peak), None) => format!("{:.6}", peak.get()),
        (None, _) => "Unavailable".to_owned(),
    };
    let protected_by_db = (rg.gain.requested.get() - rg.gain.applied.get()).max(0.0);

    section = section
        .child(label(
            "rg-status-summary",
            format!(
                "Status: {status_text} · Effective mode: {} · Context: {context_text} · Source: {source_text}",
                effective_mode_name(rg.effective_mode),
            ),
        ))
        .child(label(
            "rg-status-gain",
            format!(
                "Requested gain: {:+.2} dB (preamp {:+.1} dB) · Applied gain: {:+.2} dB",
                rg.gain.requested.get(),
                rg.preamp.get(),
                rg.gain.applied.get(),
            ),
        ))
        .child(label("rg-status-peak", format!("Peak: {peak_text}")));

    if protected_by_db > 0.01 {
        section = section.child(label(
            "rg-status-protected",
            format!(
                "Peak protection attenuated gain by {:.2} dB to stay within {:.1} dBFS.",
                protected_by_db,
                rg.ceiling_dbfs.get(),
            ),
        ));
    }
    if rg.true_peak_limiter {
        section = section.child(muted(
            "rg-status-limiter",
            &format!(
                "True-peak limiter active at {:.1} dBFS ceiling.",
                rg.ceiling_dbfs.get()
            ),
            cx,
        ));
    }
    if rg.clipping_risk {
        section = section.child(warning(
            "rg-status-clipping-risk",
            format!(
                "Clipping risk: requested gain {:+.2} dB pushes the peak above {:.1} dBFS while peak protection is Off.",
                rg.gain.requested.get(),
                rg.ceiling_dbfs.get(),
            ),
            cx,
        ));
    }
    if let Some(reason) = reason {
        section = section.child(warning("rg-status-reason", reason.to_owned(), cx));
    }
    section.into_any_element()
}

fn render_source_comparison(comparison: Option<&SourceComparison>, cx: &App) -> AnyElement {
    let mut section = v_flex()
        .id("replaygain-source-comparison")
        .gap_2()
        .child(heading("Source comparison"));

    let Some(comparison) = comparison else {
        return section
            .child(muted(
                "rg-comparison-empty",
                "Play or select a local track to compare App library analysis and File tags.",
                cx,
            ))
            .into_any_element();
    };

    let app_line = match &comparison.app {
        AppSourceSummary::NotScanned => "App library: Not scanned".to_owned(),
        AppSourceSummary::Stale { reason } => format!("App library: Stale ({reason})"),
        AppSourceSummary::Valid { peak_method, tags } => format!(
            "App library ({}): {}",
            match peak_method {
                PeakMethod::Sample => "Sample peak",
                PeakMethod::TruePeak => "True peak",
            },
            format_tags_summary(tags)
        ),
    };

    let file_line = match &comparison.file_tags {
        FileTagSummary::Unsupported => "File tags: Not supported for this format".to_owned(),
        FileTagSummary::None => "File tags: None".to_owned(),
        FileTagSummary::Present { tags } => format!("File tags: {}", format_tags_summary(tags)),
        FileTagSummary::Invalid { reason, tags } => {
            if tags.is_empty() {
                format!("File tags: Invalid ({reason})")
            } else {
                format!(
                    "File tags: {} (invalid fields: {reason})",
                    format_tags_summary(tags)
                )
            }
        }
    };

    section = section
        .child(label("rg-comparison-app", app_line))
        .child(label("rg-comparison-file", file_line));

    if comparison.differs {
        section = section.child(warning(
            "rg-comparison-differs",
            "App library and file tags differ for this track. Select the source you want above, or write tags explicitly from ReplayGain."
                .to_owned(),
            cx,
        ));
    }
    section.into_any_element()
}

fn format_tags_summary(tags: &ReplayGainTags) -> String {
    let track_gain = tags
        .track_gain
        .map(|g| format!("{:+.2} dB", g.get()))
        .unwrap_or_else(|| "—".to_owned());
    let track_peak = tags
        .track_peak
        .map(|p| format!("{:.6}", p.get()))
        .unwrap_or_else(|| "—".to_owned());
    let album_gain = tags
        .album_gain
        .map(|g| format!("{:+.2} dB", g.get()))
        .unwrap_or_else(|| "—".to_owned());
    let album_peak = tags
        .album_peak
        .map(|p| format!("{:.6}", p.get()))
        .unwrap_or_else(|| "—".to_owned());
    format!("Track {track_gain} (peak {track_peak}) · Album {album_gain} (peak {album_peak})")
}

fn mode_name(mode: ReplayGainMode) -> &'static str {
    match mode {
        ReplayGainMode::Off => "Off",
        ReplayGainMode::Track => "Track",
        ReplayGainMode::Album => "Album",
        ReplayGainMode::Auto => "Auto",
    }
}

fn effective_mode_name(mode: EffectiveGainMode) -> &'static str {
    match mode {
        EffectiveGainMode::Off => "Off",
        EffectiveGainMode::Track => "Track",
        EffectiveGainMode::Album => "Album",
    }
}

fn provenance_name(provenance: PeakProvenance) -> &'static str {
    match provenance {
        PeakProvenance::Sample => "Sample peak",
        PeakProvenance::TruePeak => "True peak",
        PeakProvenance::FileTag => "File tag",
    }
}

fn heading(text: &'static str) -> impl IntoElement {
    div()
        .id(text)
        .role(Role::Heading)
        .aria_level(2)
        .aria_label(text)
        .text_sm()
        .font_semibold()
        .child(text)
}

fn label(id: impl Into<gpui_kit::ElementId>, text: String) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .role(Role::Label)
        .aria_value(text.clone())
        .text_sm()
        .child(text)
}

fn muted(id: &'static str, text: &str, cx: &App) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Label)
        .aria_value(text.to_owned())
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_owned())
}

fn warning(id: &'static str, text: String, cx: &App) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Alert)
        .aria_label(text.clone())
        .text_sm()
        .text_color(cx.theme().warning)
        .child(text)
}
