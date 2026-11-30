//! Live checks for the Windows WebView2 YouTube player host (issue #15).
//!
//! ```text
//! webview2_probe gate-a [--video ID] [--out FILE]
//! webview2_probe missing-runtime
//! webview2_probe interactive --content player|music (--profile DIR | --disposable)
//!                            [--video ID] [--seconds N]
//! webview2_probe browser --profile DIR [--video ID]
//! webview2_probe meter --pids PID,PID,... [--samples N] [--interval-ms MS]
//! ```
//!
//! `gate-a` plays a public item in a visible window with a disposable profile, measures the
//! WebView2 audio session's peak meter, drives pause, resume and seek, kills its own WebView2
//! processes to exercise recovery, then closes and deletes the profile. It prints JSON lines and
//! writes a summary to `--out`. `interactive` opens a visible player or YouTube Music page and
//! logs only states and redacted locations; the owner uses it for the account check.
//!
//! `browser` drives the app's `YouTubeMusicBrowser` thread on a new, empty profile folder: it
//! checks the session, plays, pauses and seeks a public item, then disconnects, which clears and
//! deletes the folder. `meter` samples the default render endpoint's session peaks for the given
//! processes, for example the WebView2 processes of a running `parabolica.exe`.

#![allow(unsafe_code)]

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("webview2_probe runs on Windows only");
    std::process::ExitCode::from(2)
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    probe::main()
}

#[cfg(windows)]
mod probe {
    use std::collections::BTreeSet;
    use std::num::NonZeroIsize;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::OnceLock;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use parabolica_domain::provider::{ProviderId, ProviderItemId, ProviderItemRef};
    use parabolica_youtube::playback::{
        BackendFailure, PlayerState, ProviderPlaybackSession, SessionEvent,
    };
    use parabolica_youtube::transport::identity::EmbedIdentity;
    use parabolica_youtube::transport::navigation::HostContent;
    use parabolica_youtube::transport::recovery::RecoveryPolicy;
    use parabolica_youtube::transport::webview2::{
        Bounds, HostError, HostEvent, HostOptions, HostProcessKind, PlayerHost, ProfileDir,
        WebView2PlaybackSession, pump_pending_messages, runtime_version,
    };
    use raw_window_handle::{
        HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
    };
    use serde_json::{Value, json};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{
        IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PropVariantToStringAlloc,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        TerminateProcess,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, IDC_ARROW,
        IsWindow, LoadCursorW, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        WS_VISIBLE,
    };
    use windows::core::{HSTRING, Interface as _, w};

    type Result<T> = std::result::Result<T, String>;

    const APP_ID: &str = "Parabolica.Desktop";
    const DEFAULT_VIDEO: &str = "M7lc1UVf-VE";
    const STILL_ACTIVE: u32 = 259;
    const SEEK_TARGET: Duration = Duration::from_secs(30);

    fn started() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    fn log(kind: &str, fields: Value) {
        println!(
            "{}",
            json!({ "ms": started().elapsed().as_millis() as u64, "kind": kind, "data": fields })
        );
    }

    fn fail(context: &str) -> impl FnOnce(String) -> String + '_ {
        move |error| format!("{context}: {error}")
    }

    fn text(error: impl ToString) -> String {
        error.to_string()
    }

    fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].as_str())
    }

    fn flag(args: &[String], name: &str) -> bool {
        args.iter().any(|arg| arg == name)
    }

    pub fn main() -> ExitCode {
        started();
        let args: Vec<String> = std::env::args().skip(1).collect();
        let result = match args.first().map(String::as_str) {
            Some("gate-a") => gate_a(&args[1..]),
            Some("missing-runtime") => missing_runtime(),
            Some("interactive") => interactive(&args[1..]),
            Some("browser") => browser(&args[1..]),
            Some("meter") => meter(&args[1..]),
            _ => Err(
                "usage: webview2_probe gate-a | missing-runtime | interactive | browser | meter"
                    .to_owned(),
            ),
        };
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                log("failed", json!({ "error": error }));
                ExitCode::FAILURE
            }
        }
    }

    fn init() -> Result<()> {
        // SAFETY: process-wide setup on the main thread before any window exists.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(text)
        }
    }

    struct ProbeWindow(HWND);

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: forwards the arguments Windows passed in.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    impl ProbeWindow {
        fn create(title: &str, width: i32, height: i32) -> Result<Self> {
            // SAFETY: registers a class and creates a top-level window owned by this thread.
            unsafe {
                let instance = GetModuleHandleW(None).map_err(text)?;
                let class = w!("ParabolicaWebView2Probe");
                let window_class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).map_err(text)?,
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassW(&window_class);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class,
                    &HSTRING::from(title),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    width,
                    height,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .map_err(text)?;
                Ok(Self(hwnd))
            }
        }

        fn is_open(&self) -> bool {
            // SAFETY: IsWindow accepts any handle value.
            unsafe { IsWindow(Some(self.0)).as_bool() }
        }

        fn bounds(&self) -> Bounds {
            let mut rect = RECT::default();
            // SAFETY: valid window and out-pointer.
            let _ = unsafe { GetClientRect(self.0, &mut rect) };
            Bounds {
                x: 0,
                y: 0,
                width: rect.right - rect.left,
                height: rect.bottom - rect.top,
            }
        }
    }

    impl HasWindowHandle for ProbeWindow {
        fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
            let hwnd = NonZeroIsize::new(self.0.0 as isize).ok_or(HandleError::Unavailable)?;
            let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
            // SAFETY: the window lives as long as `self`.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    impl Drop for ProbeWindow {
        fn drop(&mut self) {
            if self.is_open() {
                // SAFETY: the window belongs to this thread.
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
    }

    /// Peak meters of the default render endpoint's audio sessions.
    struct Meter {
        manager: IAudioSessionManager2,
        device_name: String,
    }

    impl Meter {
        fn default_render() -> Result<Self> {
            // SAFETY: COM calls with valid arguments on this STA thread.
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(text)?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(text)?;
                let manager: IAudioSessionManager2 =
                    device.Activate(CLSCTX_ALL, None).map_err(text)?;
                Ok(Self {
                    manager,
                    device_name: friendly_name(&device).unwrap_or_default(),
                })
            }
        }

        /// The highest current peak among sessions owned by `pids`, with the owning PIDs.
        fn peak(&self, pids: &BTreeSet<u32>) -> Result<(Option<f32>, BTreeSet<u32>)> {
            // SAFETY: COM calls with valid arguments on this STA thread.
            unsafe {
                let sessions = self.manager.GetSessionEnumerator().map_err(text)?;
                let count = sessions.GetCount().map_err(text)?;
                let mut peak: Option<f32> = None;
                let mut owners = BTreeSet::new();
                for index in 0..count {
                    let control = sessions.GetSession(index).map_err(text)?;
                    let control2: IAudioSessionControl2 = control.cast().map_err(text)?;
                    let pid = control2.GetProcessId().unwrap_or(0);
                    if !pids.contains(&pid) {
                        continue;
                    }
                    let meter: IAudioMeterInformation = control.cast().map_err(text)?;
                    let value = meter.GetPeakValue().map_err(text)?;
                    owners.insert(pid);
                    peak = Some(peak.map_or(value, |current| current.max(value)));
                }
                Ok((peak, owners))
            }
        }
    }

    fn friendly_name(device: &IMMDevice) -> Option<String> {
        // SAFETY: the property value is cleared and the string freed before returning.
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ).ok()?;
            let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
            let name = PropVariantToStringAlloc(&value).ok().map(|text| {
                let name = text.to_string().unwrap_or_default();
                CoTaskMemFree(Some(text.0.cast()));
                name
            });
            let _ = PropVariantClear(&mut value);
            name
        }
    }

    fn terminate(pid: u32) -> Result<()> {
        // SAFETY: the handle is closed after use; `pid` is one of this probe's own WebView2
        // processes.
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, false, pid).map_err(text)?;
            let result = TerminateProcess(handle, 1).map_err(text);
            let _ = CloseHandle(handle);
            result
        }
    }

    fn is_alive(pid: u32) -> bool {
        // SAFETY: the handle is closed after use.
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut code = 0;
            let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE;
            let _ = CloseHandle(handle);
            alive
        }
    }

    fn event_json(event: &SessionEvent) -> Value {
        match event {
            SessionEvent::Ready => json!({ "event": "ready" }),
            SessionEvent::State {
                generation,
                state,
                position,
                duration,
            } => json!({
                "event": "state",
                "generation": generation.get(),
                "state": format!("{state:?}"),
                "position": position.as_secs_f64(),
                "duration": duration.as_secs_f64(),
            }),
            SessionEvent::Progress {
                generation,
                position,
                ..
            } => json!({
                "event": "progress",
                "generation": generation.get(),
                "position": position.as_secs_f64(),
            }),
            SessionEvent::Error { generation, error } => json!({
                "event": "error",
                "generation": generation.get(),
                "error": format!("{error:?}"),
            }),
            SessionEvent::Recovering(failure) => {
                json!({ "event": "recovering", "failure": format!("{failure:?}") })
            }
            SessionEvent::Terminal(error) => {
                json!({ "event": "terminal", "error": format!("{error:?}") })
            }
            SessionEvent::Closed { generation } => {
                json!({ "event": "closed", "generation": generation.get() })
            }
        }
    }

    struct Run {
        session: WebView2PlaybackSession,
        position: Duration,
        referers: BTreeSet<String>,
        missing_referer: usize,
        rejected: usize,
        audio_flags: Vec<bool>,
        pids_seen: BTreeSet<u32>,
    }

    impl Run {
        /// Dispatches window messages and handles pending events; returns them.
        fn step(&mut self) -> Vec<SessionEvent> {
            pump_pending_messages();
            let mut events = Vec::new();
            while let Some(event) = self.session.poll_event() {
                if !matches!(event, SessionEvent::Progress { .. }) {
                    log("session", event_json(&event));
                }
                if let SessionEvent::Progress { position, .. }
                | SessionEvent::State { position, .. } = &event
                {
                    self.position = *position;
                }
                events.push(event);
            }
            for diagnostic in self.session.take_diagnostics() {
                match &diagnostic {
                    HostEvent::Page(_) => continue,
                    HostEvent::EmbedRequested { referer } => match referer {
                        Some(referer) => {
                            self.referers.insert(referer.clone());
                        }
                        None => self.missing_referer += 1,
                    },
                    HostEvent::MessageRejected(_) => self.rejected += 1,
                    HostEvent::PlayingAudio(playing) => self.audio_flags.push(*playing),
                    _ => {}
                }
                log("host", json!(format!("{diagnostic:?}")));
            }
            events
        }

        fn idle(&mut self, duration: Duration) {
            let deadline = Instant::now() + duration;
            while Instant::now() < deadline {
                self.step();
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn wait_for<T>(
            &mut self,
            what: &str,
            timeout: Duration,
            mut matcher: impl FnMut(&SessionEvent) -> Option<T>,
        ) -> Result<T> {
            let deadline = Instant::now() + timeout;
            loop {
                for event in self.step() {
                    if let Some(found) = matcher(&event) {
                        return Ok(found);
                    }
                    if let SessionEvent::Terminal(error) = event {
                        return Err(format!(
                            "terminal error while waiting for {what}: {error:?}"
                        ));
                    }
                }
                if Instant::now() >= deadline {
                    return Err(format!("timed out after {timeout:?} waiting for {what}"));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn wait_state(&mut self, wanted: PlayerState, timeout: Duration) -> Result<Duration> {
            self.wait_for(&format!("{wanted:?}"), timeout, |event| match event {
                SessionEvent::State {
                    state, position, ..
                } if *state == wanted => Some(*position),
                _ => None,
            })
        }

        fn pids(&mut self) -> Result<BTreeSet<u32>> {
            let processes = self.session.host().processes().map_err(text)?;
            let pids: BTreeSet<u32> = processes.iter().map(|process| process.pid).collect();
            self.pids_seen.extend(&pids);
            Ok(pids)
        }

        /// Samples the meter every 100 ms while handling events.
        fn meter(&mut self, meter: &Meter, samples: usize) -> Result<Value> {
            let pids = self.pids()?;
            let mut peaks = Vec::with_capacity(samples);
            let mut owners = BTreeSet::new();
            for _ in 0..samples {
                let (peak, sample_owners) = meter.peak(&pids)?;
                owners.extend(sample_owners);
                peaks.push(peak.unwrap_or(0.0));
                self.idle(Duration::from_millis(100));
            }
            let max = peaks.iter().copied().fold(0.0_f32, f32::max);
            let mean = peaks.iter().sum::<f32>() / peaks.len() as f32;
            let nonzero = peaks.iter().filter(|peak| **peak > 0.0).count();
            Ok(json!({
                "samples": samples,
                "max": max,
                "mean": mean,
                "nonzero": nonzero,
                "session_pids": owners,
            }))
        }

        /// Kills `target` candidates one at a time until the session reports a failure.
        /// Renderers that host no frame (spares) exit without one and are skipped.
        fn kill(&mut self, target: Target) -> Result<(Vec<Value>, SessionEvent)> {
            let mut attempts = Vec::new();
            let mut tried = BTreeSet::new();
            loop {
                let processes = self.session.host().processes().map_err(text)?;
                self.pids_seen
                    .extend(processes.iter().map(|process| process.pid));
                let mut candidates: Vec<(u32, u64)> = processes
                    .iter()
                    .filter(|process| process.kind == target.kind())
                    .filter(|process| !tried.contains(&process.pid))
                    .map(|process| (process.pid, working_set(process.pid)))
                    .collect();
                candidates.sort_by_key(|(_, bytes)| *bytes);
                if target.largest_first() {
                    candidates.reverse();
                }
                let (pid, bytes) = *candidates
                    .first()
                    .ok_or_else(|| format!("no {target:?} candidate left in {processes:?}"))?;
                tried.insert(pid);
                log(
                    "kill",
                    json!({ "target": format!("{target:?}"), "pid": pid, "working_set": bytes }),
                );
                terminate(pid)?;
                let deadline = Instant::now() + Duration::from_secs(8);
                let outcome = loop {
                    let found = self.step().into_iter().find(|event| {
                        matches!(
                            event,
                            SessionEvent::Recovering(_) | SessionEvent::Terminal(_)
                        )
                    });
                    if found.is_some() || Instant::now() >= deadline {
                        break found;
                    }
                    thread::sleep(Duration::from_millis(10));
                };
                attempts.push(json!({
                    "pid": pid,
                    "working_set": bytes,
                    "outcome": outcome.as_ref().map(event_json),
                }));
                if let Some(outcome) = outcome {
                    return Ok((attempts, outcome));
                }
            }
        }

        /// Kills one of this host's processes and waits for the session to play again.
        fn kill_and_recover(&mut self, target: Target) -> Result<Value> {
            let position_before = self.position;
            let browser_before = self.session.host().browser_process_id();
            let killed_at = Instant::now();
            let (attempts, outcome) = self.kill(target)?;
            let SessionEvent::Recovering(failure) = outcome else {
                return Err(format!("{target:?} ended the session: {outcome:?}"));
            };
            self.wait_for("ready after recovery", Duration::from_secs(30), |event| {
                (*event == SessionEvent::Ready).then_some(())
            })?;
            let resumed_at = self.wait_state(PlayerState::Playing, Duration::from_secs(30))?;
            let recovered_ms = killed_at.elapsed().as_millis() as u64;
            self.idle(Duration::from_secs(2));
            Ok(json!({
                "target": format!("{target:?}"),
                "kills": attempts,
                "failure": format!("{failure:?}"),
                "expected_failure": format!("{:?}", target.failure()),
                "position_before": position_before.as_secs_f64(),
                "resumed_at": resumed_at.as_secs_f64(),
                "position_2s_later": self.position.as_secs_f64(),
                "recovered_ms": recovered_ms,
                "browser_pid_before": browser_before,
                "browser_pid_after": self.session.host().browser_process_id(),
            }))
        }
    }

    /// Which of the host's own processes to kill. Reading WebView2 158's per-process frame
    /// information crashes, so renderers are chosen by size: the YouTube player frame's
    /// renderer is much larger than the static page's. The failure kind WebView2 reports
    /// confirms which one it was.
    #[derive(Debug, Clone, Copy)]
    enum Target {
        PlayerFrame,
        PageRenderer,
        Browser,
    }

    impl Target {
        fn kind(self) -> HostProcessKind {
            match self {
                Self::PlayerFrame | Self::PageRenderer => HostProcessKind::Renderer,
                Self::Browser => HostProcessKind::Browser,
            }
        }

        fn largest_first(self) -> bool {
            matches!(self, Self::PlayerFrame)
        }

        fn failure(self) -> BackendFailure {
            match self {
                Self::PlayerFrame => BackendFailure::PlayerFrameExited,
                Self::PageRenderer => BackendFailure::PageExited,
                Self::Browser => BackendFailure::BrowserExited,
            }
        }
    }

    fn working_set(pid: u32) -> u64 {
        // SAFETY: the handle is closed after use; the counters struct is a valid out-pointer.
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return 0;
            };
            let mut counters = PROCESS_MEMORY_COUNTERS::default();
            let ok = GetProcessMemoryInfo(
                handle,
                &mut counters,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
            .is_ok();
            let _ = CloseHandle(handle);
            if ok {
                counters.WorkingSetSize as u64
            } else {
                0
            }
        }
    }

    fn youtube_item(video: &str) -> ProviderItemRef {
        ProviderItemRef {
            provider: ProviderId::YouTubeMusic,
            item: ProviderItemId(video.to_owned()),
        }
    }

    fn gate_a(args: &[String]) -> Result<()> {
        let video = option(args, "--video").unwrap_or(DEFAULT_VIDEO);
        let out = option(args, "--out").map(PathBuf::from);
        init()?;
        let runtime = runtime_version().map_err(text)?;
        let identity = EmbedIdentity::from_app_id(APP_ID).map_err(text)?;
        let profile = ProfileDir::disposable().map_err(text)?;
        let profile_path = profile.path().to_owned();
        log(
            "start",
            json!({ "runtime": runtime, "identity": identity.origin(), "video": video, "profile": profile_path }),
        );

        let meter = Meter::default_render()?;
        log(
            "audio_device",
            json!({ "default_render": meter.device_name }),
        );
        let window = ProbeWindow::create("Parabolica WebView2 player probe", 1040, 640)?;
        let bounds = window.bounds();
        let session = WebView2PlaybackSession::create(
            &window,
            bounds,
            HostOptions {
                profile,
                identity: identity.clone(),
                content: HostContent::Player,
                dev_tools: false,
            },
            RecoveryPolicy::new(3, Duration::from_secs(300)),
        )
        .map_err(text)?;
        let mut run = Run {
            session,
            position: Duration::ZERO,
            referers: BTreeSet::new(),
            missing_referer: 0,
            rejected: 0,
            audio_flags: Vec::new(),
            pids_seen: BTreeSet::new(),
        };

        let steps = gate_a_steps(&mut run, &meter, video);
        if let Err(error) = &steps {
            log("failed_step", json!({ "error": error }));
        }
        let referers = run.referers.clone();
        let missing_referer = run.missing_referer;
        let rejected = run.rejected;
        let audio_flags = run.audio_flags.clone();
        let pids_seen = run.pids_seen.clone();
        let close = run.session.close().map_err(text);
        let profile_exists = profile_path.exists();
        let alive: Vec<u32> = pids_seen
            .iter()
            .copied()
            .filter(|pid| is_alive(*pid))
            .collect();
        drop(window);

        let mut summary = json!({
            "platform": "Windows 11 x64",
            "webview2_runtime": runtime,
            "audio_device": meter.device_name,
            "video": video,
            "identity_origin": identity.origin(),
            "embed_referers_seen": referers,
            "embed_requests_without_referer": missing_referer,
            "rejected_messages": rejected,
            "document_playing_audio_flags": audio_flags,
            "close": close.as_ref().map(|()| "ok").map_err(String::clone),
            "profile_exists_after_close": profile_exists,
            "webview2_pids_seen": pids_seen,
            "webview2_pids_alive_after_close": alive,
        });
        match &steps {
            Ok(Value::Object(fields)) => {
                for (key, value) in fields {
                    summary[key] = value.clone();
                }
            }
            Ok(_) => {}
            Err(error) => summary["failed_step"] = json!(error),
        }
        log("summary", summary.clone());
        if let Some(out) = out {
            std::fs::write(&out, serde_json::to_string_pretty(&summary).map_err(text)?)
                .map_err(text)?;
        }
        steps?;
        close?;
        if profile_exists || !alive.is_empty() {
            return Err("cleanup incomplete".to_owned());
        }
        Ok(())
    }

    fn gate_a_steps(run: &mut Run, meter: &Meter, video: &str) -> Result<Value> {
        run.wait_for("ready", Duration::from_secs(30), |event| {
            (*event == SessionEvent::Ready).then_some(())
        })
        .map_err(fail("player page"))?;
        let ready_ms = started().elapsed().as_millis() as u64;
        let generation = run
            .session
            .load(youtube_item(video), Duration::ZERO)
            .map_err(text)?;
        let load_at = Instant::now();
        let first_playing = run
            .wait_state(PlayerState::Playing, Duration::from_secs(30))
            .map_err(fail("first playback"))?;
        let to_playing_ms = load_at.elapsed().as_millis() as u64;

        let advance_start = (Instant::now(), run.position);
        run.idle(Duration::from_secs(6));
        let advance = json!({
            "wall_seconds": advance_start.0.elapsed().as_secs_f64(),
            "from": advance_start.1.as_secs_f64(),
            "to": run.position.as_secs_f64(),
        });

        let meter_intro = run.meter(meter, 10)?;

        run.session.seek(SEEK_TARGET).map_err(text)?;
        let seek_sent = Instant::now();
        let landed = run
            .wait_for("seek", Duration::from_secs(15), |event| match event {
                SessionEvent::Progress { position, .. } | SessionEvent::State { position, .. }
                    if *position >= SEEK_TARGET - Duration::from_millis(500)
                        && *position < SEEK_TARGET + Duration::from_secs(3) =>
                {
                    Some(*position)
                }
                _ => None,
            })
            .map_err(fail("seek"))?;
        let seek_ms = seek_sent.elapsed().as_millis() as u64;
        run.idle(Duration::from_secs(3));
        let after_seek = run.position;
        let meter_playing = run.meter(meter, 30)?;

        run.session.pause().map_err(text)?;
        let paused_at = run
            .wait_state(PlayerState::Paused, Duration::from_secs(10))
            .map_err(fail("pause"))?;
        let paused_since = Instant::now();
        run.idle(Duration::from_secs(1));
        let meter_paused = run.meter(meter, 20)?;
        let paused_wall_seconds = paused_since.elapsed().as_secs_f64();

        run.session.play().map_err(text)?;
        let resumed_at = run
            .wait_state(PlayerState::Playing, Duration::from_secs(10))
            .map_err(fail("resume"))?;
        run.idle(Duration::from_secs(2));
        let after_resume = run.position;
        let meter_resumed = run.meter(meter, 10)?;

        let recovery = [Target::PlayerFrame, Target::PageRenderer, Target::Browser]
            .into_iter()
            .map(|target| run.kill_and_recover(target))
            .collect::<Result<Vec<_>>>()?;
        let meter_after_recovery = run.meter(meter, 10)?;

        run.session.stop().map_err(text)?;
        let stopped = run.wait_for("stop", Duration::from_secs(10), |event| match event {
            SessionEvent::State { state, .. }
                if matches!(state, PlayerState::Unstarted | PlayerState::Cued) =>
            {
                Some(format!("{state:?}"))
            }
            _ => None,
        })?;

        // A fourth failure inside the policy window must end the session instead of looping.
        let (bounded_kills, outcome) = run.kill(Target::PageRenderer)?;
        let SessionEvent::Terminal(terminal) = outcome else {
            return Err(format!(
                "the fourth failure did not end the session: {outcome:?}"
            ));
        };
        let terminal = json!({ "kills": bounded_kills, "terminal": format!("{terminal:?}") });
        let command_after_terminal = format!("{:?}", run.session.play());

        Ok(json!({
            "generation": generation.get(),
            "ready_ms": ready_ms,
            "load_to_playing_ms": to_playing_ms,
            "first_playing_position": first_playing.as_secs_f64(),
            "advance": advance,
            "meter_intro": meter_intro,
            "seek_target": SEEK_TARGET.as_secs_f64(),
            "seek_landed": landed.as_secs_f64(),
            "seek_ms": seek_ms,
            "position_3s_after_seek": after_seek.as_secs_f64(),
            "meter_playing": meter_playing,
            "paused_position": paused_at.as_secs_f64(),
            "paused_wall_seconds": paused_wall_seconds,
            "meter_paused": meter_paused,
            "resumed_position": resumed_at.as_secs_f64(),
            "position_2s_after_resume": after_resume.as_secs_f64(),
            "meter_resumed": meter_resumed,
            "recovery": recovery,
            "meter_after_recovery": meter_after_recovery,
            "stopped_state": stopped,
            "bounded_recovery_terminal": terminal,
            "command_after_terminal": command_after_terminal,
        }))
    }

    fn missing_runtime() -> Result<()> {
        init()?;
        let empty = ProfileDir::disposable().map_err(text)?;
        // SAFETY: single-threaded at this point; WebView2 reads this variable to pick the
        // runtime, and an empty folder has none.
        unsafe { std::env::set_var("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER", empty.path()) };
        let version = runtime_version();
        let window = ProbeWindow::create("Parabolica WebView2 missing-runtime probe", 400, 400)?;
        let (sender, _receiver) = mpsc::channel();
        let profile = ProfileDir::disposable().map_err(text)?;
        let profile_path = profile.path().to_owned();
        let create = PlayerHost::create(
            &window,
            window.bounds(),
            HostOptions {
                profile,
                identity: EmbedIdentity::from_app_id(APP_ID).map_err(text)?,
                content: HostContent::Player,
                dev_tools: false,
            },
            sender,
        );
        let create_result = match &create {
            Ok(_) => "created".to_owned(),
            Err(error) => format!("{error:?}"),
        };
        drop(create);
        drop(window);
        let _ = std::fs::remove_dir_all(&profile_path);
        let _ = std::fs::remove_dir_all(empty.path());
        let summary = json!({
            "runtime_version": format!("{version:?}"),
            "create": create_result,
            "temp_dirs_removed": !profile_path.exists() && !empty.path().exists(),
        });
        log("summary", summary);
        match (version, create_result.as_str()) {
            (Err(HostError::RuntimeUnavailable), "RuntimeUnavailable") => Ok(()),
            _ => Err("missing runtime was not reported".to_owned()),
        }
    }

    fn interactive(args: &[String]) -> Result<()> {
        let content = match option(args, "--content") {
            Some("player") => HostContent::Player,
            Some("music") => HostContent::YouTubeMusic,
            _ => return Err("--content player|music is required".to_owned()),
        };
        let profile = if flag(args, "--disposable") {
            ProfileDir::disposable().map_err(text)?
        } else {
            let path = option(args, "--profile").ok_or("--profile DIR or --disposable")?;
            std::fs::create_dir_all(path).map_err(text)?;
            ProfileDir::persistent(PathBuf::from(path))
        };
        let seconds = option(args, "--seconds")
            .map(|value| value.parse::<u64>().map_err(text))
            .transpose()?;
        let video = option(args, "--video").unwrap_or(DEFAULT_VIDEO);
        init()?;
        log(
            "start",
            json!({
                "runtime": runtime_version().map_err(text)?,
                "content": format!("{content:?}"),
                "profile_disposable": profile.is_disposable(),
            }),
        );
        let identity = EmbedIdentity::from_app_id(APP_ID).map_err(text)?;
        let options = HostOptions {
            profile,
            identity,
            content,
            dev_tools: false,
        };
        let window = ProbeWindow::create("Parabolica WebView2", 1280, 860)?;
        let deadline = seconds.map(|seconds| Instant::now() + Duration::from_secs(seconds));
        let mut bounds = window.bounds();
        let open = |deadline: Option<Instant>| {
            window.is_open() && deadline.is_none_or(|deadline| Instant::now() < deadline)
        };

        let close = match content {
            HostContent::Player => {
                let session = WebView2PlaybackSession::create(
                    &window,
                    bounds,
                    options,
                    RecoveryPolicy::default(),
                )
                .map_err(text)?;
                let mut run = Run {
                    session,
                    position: Duration::ZERO,
                    referers: BTreeSet::new(),
                    missing_referer: 0,
                    rejected: 0,
                    audio_flags: Vec::new(),
                    pids_seen: BTreeSet::new(),
                };
                let mut loaded = false;
                while open(deadline) {
                    for event in run.step() {
                        if event == SessionEvent::Ready && !loaded {
                            run.session
                                .cue(youtube_item(video), Duration::ZERO)
                                .map_err(text)?;
                            loaded = true;
                        }
                    }
                    let current = window.bounds();
                    if current != bounds && run.session.host_mut().set_bounds(current).is_ok() {
                        bounds = current;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                run.session.close()
            }
            HostContent::YouTubeMusic => {
                let (sender, receiver) = mpsc::channel();
                let mut host =
                    PlayerHost::create(&window, bounds, options, sender).map_err(text)?;
                while open(deadline) {
                    pump_pending_messages();
                    while let Ok(event) = receiver.try_recv() {
                        log("host", json!(format!("{event:?}")));
                    }
                    let current = window.bounds();
                    if current != bounds && host.set_bounds(current).is_ok() {
                        bounds = current;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                host.close()
            }
        };
        drop(window);
        log("closed", json!({ "result": format!("{close:?}") }));
        close.map_err(text)
    }

    fn meter(args: &[String]) -> Result<()> {
        let pids: BTreeSet<u32> = option(args, "--pids")
            .ok_or("--pids is required")?
            .split(',')
            .map(|pid| pid.trim().parse::<u32>().map_err(text))
            .collect::<Result<_>>()?;
        let samples: usize = option(args, "--samples")
            .unwrap_or("20")
            .parse()
            .map_err(text)?;
        let interval: u64 = option(args, "--interval-ms")
            .unwrap_or("100")
            .parse()
            .map_err(text)?;
        init()?;
        let meter = Meter::default_render()?;
        let mut peaks = Vec::with_capacity(samples);
        let mut owners = BTreeSet::new();
        for _ in 0..samples {
            let (peak, owned) = meter.peak(&pids)?;
            owners.extend(owned);
            peaks.push(peak.unwrap_or(0.0));
            thread::sleep(Duration::from_millis(interval));
        }
        let max = peaks.iter().copied().fold(0.0f32, f32::max);
        let nonzero = peaks.iter().filter(|peak| **peak > 0.0).count();
        log(
            "meter",
            json!({
                "device": meter.device_name,
                "session_pids": owners,
                "samples": samples,
                "nonzero": nonzero,
                "max_peak": max,
            }),
        );
        Ok(())
    }

    fn browser(args: &[String]) -> Result<()> {
        use parabolica_youtube::transport::browser::YouTubeMusicBrowser;

        let profile = PathBuf::from(option(args, "--profile").ok_or("--profile DIR")?);
        if profile.exists() {
            return Err("--profile must name a folder that does not exist yet".to_owned());
        }
        let video = option(args, "--video").unwrap_or(DEFAULT_VIDEO);
        log(
            "start",
            json!({ "runtime": runtime_version().map_err(text)? }),
        );
        let (browser, mut player) = YouTubeMusicBrowser::start(profile.clone());

        let inspected = browser.inspect();
        log("inspect", json!(format!("{inspected:?}")));
        inspected.map_err(text)?;

        let wait = |player: &mut parabolica_youtube::transport::browser::RemotePlaybackSession,
                    wanted: PlayerState,
                    timeout: Duration|
         -> Result<Duration> {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                while let Some(event) = player.poll_event() {
                    log("event", event_json(&event));
                    if let SessionEvent::State {
                        state, position, ..
                    } = event
                        && state == wanted
                    {
                        return Ok(position);
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(format!("no {wanted:?} within {timeout:?}"))
        };
        let generation = player
            .load(youtube_item(video), Duration::ZERO)
            .map_err(text)?;
        log("loaded", json!({ "generation": generation.get() }));
        wait(&mut player, PlayerState::Playing, Duration::from_secs(30))?;
        thread::sleep(Duration::from_secs(4));
        player.pause().map_err(text)?;
        let paused = wait(&mut player, PlayerState::Paused, Duration::from_secs(10))?;
        player.seek(SEEK_TARGET).map_err(text)?;
        player.play().map_err(text)?;
        let resumed = wait(&mut player, PlayerState::Playing, Duration::from_secs(10))?;
        thread::sleep(Duration::from_secs(2));
        log(
            "transport",
            json!({ "paused_at": paused.as_secs_f64(), "resumed_at": resumed.as_secs_f64() }),
        );
        player.close().map_err(text)?;
        let profile_after_play = profile.exists();

        let cleared = browser.clear();
        log("clear", json!(format!("{cleared:?}")));
        cleared.map_err(text)?;
        let profile_after_clear = profile.exists();
        let after = browser.inspect();
        log("inspect_after_clear", json!(format!("{after:?}")));
        let profile_after_inspect = profile.exists();
        browser.shutdown();
        let _ = std::fs::remove_dir_all(&profile);
        log(
            "done",
            json!({
                "profile_existed_after_play": profile_after_play,
                "profile_exists_after_clear": profile_after_clear,
                "profile_recreated_by_inspect": profile_after_inspect,
                "profile_removed": !profile.exists(),
            }),
        );
        Ok(())
    }
}
