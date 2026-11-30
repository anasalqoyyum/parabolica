use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Bounds, Point, TestAppContext, WindowBounds, WindowOptions, px, size,
};
use parabolica_domain::gain::{
    AnalysisSource, AppliedGain, Decibels, EffectiveGainMode, GainMeasurement, GainSourceStatus,
    LinearPeak, PeakMethod, PeakProtection, PeakProvenance, PlaybackContext, ReplayGainMode,
    ReplayGainSettings, ResolvedReplayGain,
};
use parabolica_storage::Storage;

use super::compact_player_label;
use crate::ui::appearance::{self, AppearanceMode};
use crate::ui::shell::{Page, SettingsSection, Shell};

#[test]
fn compact_player_label_hides_when_off_and_reports_active_states() {
    let off = ReplayGainSettings::default();
    assert_eq!(compact_player_label(off, None), None);

    let track = ReplayGainSettings {
        mode: ReplayGainMode::Track,
        ..Default::default()
    };
    assert_eq!(
        compact_player_label(track, None).as_deref(),
        Some("RG Track")
    );

    let mut measured = ResolvedReplayGain::bypassed(PlaybackContext::Mixed, track);
    measured.effective_mode = EffectiveGainMode::Track;
    measured.status = GainSourceStatus::Measured {
        measurement: GainMeasurement {
            gain: Decibels::new(-6.4).unwrap(),
            peak: LinearPeak::new(0.8),
            peak_method: PeakMethod::Sample,
        },
        peak_provenance: PeakProvenance::Sample,
    };
    measured.gain = AppliedGain {
        requested: Decibels::new(-6.4).unwrap(),
        applied: Decibels::new(-6.4).unwrap(),
    };
    assert_eq!(
        compact_player_label(track, Some(&measured)).as_deref(),
        Some("RG Track · -6.4 dB")
    );

    measured.gain.requested = Decibels::new(-5.15).unwrap();
    assert_eq!(
        compact_player_label(track, Some(&measured)).as_deref(),
        Some("RG Track · -6.4 dB · Protected")
    );

    measured.gain.requested = Decibels::new(-6.4).unwrap();
    measured.clipping_risk = true;
    assert_eq!(
        compact_player_label(track, Some(&measured)).as_deref(),
        Some("RG Track · -6.4 dB · Clip risk")
    );

    measured.status = GainSourceStatus::Stale {
        reason: "Changed".into(),
    };
    assert_eq!(
        compact_player_label(track, Some(&measured)).as_deref(),
        Some("RG Track · Stale")
    );
}

#[gpui_kit::test]
fn settings_replaygain_controls_update_queue_settings_and_persist(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open(dir.path().join("app.db")).unwrap();

    let (window, shell) = cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::shell::init(cx);
        crate::ui::library::init(Some(storage.clone()), cx);
        appearance::init(Some(AppearanceMode::Light), Some(storage.clone()), cx);
        let bounds = Bounds {
            origin: Point::default(),
            size: size(px(1280.), px(900.)),
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Shell::new(None, window, cx))
        })
        .expect("open shell")
    });

    cx.update(|cx| {
        shell.update(cx, |shell, cx| {
            shell.navigate(Page::Settings(SettingsSection::ReplayGain), cx);
        });
    });

    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("replaygain-settings").is_some());
        assert!(window.try_find("not-available").is_none());
        window.click("preamp-with-rg-inc", cx);
        window.click("preamp-with-rg-inc", cx);
        window.click("preamp-without-rg-dec", cx);
    })
    .unwrap();

    let queue = cx.update(|cx| shell.read(cx).player().read(cx).queue());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = queue.snapshot();
        if (state.replaygain_settings.preamp_with_rg.get() - 2.0).abs() < 0.01
            && (state.replaygain_settings.preamp_without_rg.get() + 1.0).abs() < 0.01
        {
            assert_eq!(state.replaygain_settings.mode, ReplayGainMode::Off);
            assert_eq!(state.replaygain_settings.source, AnalysisSource::AppLibrary);
            assert_eq!(
                state.replaygain_settings.peak_protection,
                PeakProtection::PreventClipping
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "settings did not update: {:?}; settings error: {:?}; queue error: {:?}",
            state.replaygain_settings,
            state.replaygain_settings_error,
            state.error
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let persisted = storage
        .preference::<super::preferences::SavedReplayGain>()
        .unwrap()
        .unwrap();
    assert!((persisted.0.preamp_with_rg.get() - 2.0).abs() < 0.01);
    assert!((persisted.0.preamp_without_rg.get() + 1.0).abs() < 0.01);
}
