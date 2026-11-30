# YouTube Music playback access and issue #15 plan

Checked 2026-11-07 against current first-party documentation; updated 2026-11-30 with the Windows results. This is the route decision and implementation record for [issue #15](https://github.com/anasalqoyyum/parabolica/issues/15). The public Linux and Windows player results, the owner's interactive account check (Gate B) and the app integration (steps 3 and 4) are recorded below. No cookie, token or account identifier is stored in the repository.

## Recommendation

Run #15 as a browser playback spike before building the catalog adapter. Test the documented YouTube IFrame player in visible Linux Chrome first, then repeat the selected route in Windows WebView2. Test a full `music.youtube.com` page as a comparison if the IFrame route cannot represent the required Music account or audio behavior. Choose only a route that actually plays the selected Music item, reports its state and supports pause and seek.

The official Data API supplies video metadata and an embed player. It does not expose a YouTube Music audio-download endpoint. Do not port `ytmusicapi` or implement native stream resolution before the browser test. That work would put the unsupported Innertube protocol at the center of the app without answering the access question.

This route can run alongside #7. Keep the spike under `crates/providers/youtube/src/{auth,transport}` and `tests/provider-live/youtube`. Do not edit #7's engine, queue controller or playback command files. Add a native WebView2 child window as a coordinated platform change after the playback test justifies it; do not solve that with unrelated GPUI rewrites.

## What the routes can establish

| Route | Established by documentation | Decision for #15 |
| --- | --- | --- |
| YouTube Data API | Video, playlist and channel operations. `videos.list` returns an embedded-player HTML value, not a general Music audio stream. [D][V] | Optional metadata support after playback works. It is not the playback implementation. |
| Visible IFrame player in WebView2 | The IFrame API supports video loading, play, pause, seek, queueing and player-state events. Google explicitly documents identification for embedded players in WebViews. [P][R] | Test first. It is the narrowest documented embedded-playback route. Account-backed YouTube Music catalog parity and output details still need live evidence. |
| Full YouTube Music page in WebView2 | WebView2 hosts web content and persists its browser profile. No official source reviewed here guarantees YouTube Music sign-in or playback in WebView2. [W] | Comparison test only. Record actual sign-in, selected-item playback and controls before selecting it. |
| `ytmusicapi` or a Rust Innertube client | `ytmusicapi` emulates browser requests and says Google does not support or endorse it. Its `get_song` documentation exposes `playabilityStatus` and expiring `streamingData`. [Y][S] | Do not make this the foundation yet. It needs a separate explicit owner decision after the documented-player test, plus a current policy review and live proof. Personal use is not a permission exception. |
| System browser opens YouTube Music | The browser itself may play music. | Does not satisfy #15's in-app playback proof or the unified-player requirement. |

There is no reviewed official YouTube Music desktop playback SDK or documented Music-specific OAuth scope. Google's normal desktop OAuth flow can authorize documented YouTube API scopes through the system browser and loopback redirect. That does not turn a YouTube Music website cookie into an OAuth access token or grant an audio stream. [O][G]

Do not send Google OAuth through WebView2. Google's OAuth policy prohibits embedded user agents under the developer's control. A website sign-in inside WebView2 and an OAuth authorization request are different flows. If a full-page session is selected, the user interacts only with Google's page; the native app must not read, inject or retain the user's password. [G]

## Constraints that shape the UI

The player cannot be a hidden audio extractor. YouTube's developer policies prohibit separating audio, modifying player functionality and background playback from a player not displayed on the user's current page or screen. The minimum embedded-player viewport is 200×200 pixels. Automatic scripted playback requires the player to be visible and more than half visible. The app must retain YouTube branding and avoid overlays on the player. [T][R]

The required-minimum-functionality document now explicitly covers desktop WebViews. It says an embedded player needs an `HTTP Referer`; where a WebView leaves it empty, the host must supply its identity using the documented approach. A bare `file://` page or an unspecified synthetic origin is not enough. [R]

Premium documentation describes background play in YouTube's mobile apps. It does not grant background playback to a hidden desktop WebView. It also lists an upper bound of 256 kbps AAC or Opus for Music streaming quality, not a promise that this integration receives that format or bitrate. Report only values the selected player actually exposes. [B][Q]

## Spike and implementation sequence

### 1. Prove rendering and control without an account

The Linux probe under `tests/provider-live/youtube` serves a local page to visible Chrome, loads the official IFrame API and checks real player events and position. It uses a temporary browser profile and stores no cookies, responses or account data. Run it with `pnpm --dir tests/provider-live/youtube probe`; its deterministic checks use `pnpm --dir tests/provider-live/youtube test`.

After this route passes, build a minimal Windows host that embeds WebView2 in a caller-supplied parent `HWND`, which is the seam a later GPUI integration needs. Keep the spike outside the production audio engine. The host uses `webview2-com` 0.39.1 rather than Microsoft's `windows-webview` 0.100 [M]: `webview2-com` links the static WebView2 loader, so no `WebView2Loader.dll` ships with the app, it builds on the workspace's `windows` 0.62, and it exposes `BrowserProcessExited`, which safe profile cleanup needs.

The host must:

- Create a dedicated WebView2 profile for Parabolica. Do not reuse the user's Edge profile or ask for copied cookie headers.
- Display the official IFrame player at a compliant size with its controls and attribution intact.
- Supply the documented WebView identity and `Referer` behavior. Test this in the actual WebView, rather than assuming a local HTML origin works.
- Send narrow commands for cue/load, play, pause and seek. Observe ready, playing, paused, ended and error states.
- Check the sender origin and validate every browser-to-host message. Use typed messages, not a generic script or native-object bridge. Microsoft recommends this for untrusted WebView content. [W]
- Handle navigation failure, an unavailable WebView2 Runtime and process exit. Recreate the control after browser-process failure; do not delete a live profile directory. [F]

Gate A: a real public, embeddable item advances its playback position and native commands can pause and seek it. A loaded thumbnail, a successful metadata response or an external browser window does not pass. The Linux run establishes this behavior in Chrome only. The Windows run must establish it again in WebView2 and add audible-output evidence. Record the platform, browser or WebView2 Runtime version, test item, elapsed playback and observed state transitions.

### Public Linux result

The structured probe passed on Linux x64 with Google Chrome 156.0.8078.79. Against the base source at `754984d2f8dad70dc664e6a8a4c85ce85a91faa2` plus this spike, the official public API-demo item `M7lc1UVf-VE` advanced to 4.096 seconds, emitted `PLAYING` then `PAUSED`, and seeked to 10 seconds with no reported player errors. Eleven deterministic tests passed, covering input validation, bounded waiting, request filtering, loopback serving and command/error behavior. The redacted result is [public-iframe-linux.json](../implementation/evidence/youtube/public-iframe-linux.json).

This is real playback through the visible browser, not a fixture or catalog query. Player state does not independently establish audible output. No signed-in account, Premium entitlement, account persistence, background behavior, native PCM, output-device control or Windows WebView2 behavior was tested. #15 and its downstream issues remain open.

### Windows WebView2 result

Gate A passed on Windows 11 Pro 10.0.26300 x64 with WebView2 Runtime 158.0.4370.33. `cargo run -p parabolica-youtube --example webview2_probe -- gate-a` plays `M7lc1UVf-VE` in a visible 1040×640 window with a disposable profile. Three consecutive runs gave the same result. The redacted summary is [webview2-gate-a-windows.json](../implementation/evidence/youtube/webview2-gate-a-windows.json).

- Identity: the host serves the player page from `https://parabolica.desktop`, the app's AppUserModelID `Parabolica.Desktop` in lowercase. WebView2 sent `Referer: https://parabolica.desktop/` with every embed request, and the player reported no errors (no 150, 152 or 153). Neither the page nor the host sets the header.
- Playback: `PLAYING` 0.55 s after the load command. The position advanced from 0.02 s to 5.73 s over 6.0 s of wall time.
- Seek and pause: seeking to 30 s landed at exactly 30.0 s. Pause held the position for 3.1 s of wall time; resume continued from 36.05 s to 36.32 s.
- Audible output: WASAPI session peak meters on the default render endpoint (DAC (FiiO Q series)), limited to the host's WebView2 processes. Peaks reached 0.652 (all 30 samples non-zero) while playing, 0.000 in all 20 samples while paused, and 0.642 after resume. The video's quiet intro peaked at 0.006. No Windows audio setting was changed.
- Recovery: the probe killed its own WebView2 processes. Killing the player frame's renderer reported `PlayerFrameExited`, killing the page renderer reported `PageExited`, and both reloaded and resumed playback within 0.75 s. Killing the browser process reported `BrowserExited`; the host waited for the exit event, recreated the WebView on the same profile and resumed within 1.4 s. A fourth failure inside the policy window ended the session with `RecoveryExhausted(PageExited)`, and later commands return that error.
- Cleanup: after close, the host waited for `BrowserProcessExited` and deleted the disposable profile. None of the host's processes remained.
- Missing runtime: pointing `WEBVIEW2_BROWSER_EXECUTABLE_FOLDER` at an empty folder made both the version check and host creation return `RuntimeUnavailable`.

The browser blocks unmuted playback that a script starts without a click inside the page, and the native play button is outside the page. The player environment therefore runs with `--autoplay-policy=no-user-gesture-required` while the player stays visible. WebView2 158 crashed when the probe read per-process frame information from `GetProcessExtendedInfos`, so the host lists processes with `GetProcessInfos` only.

A disposable-profile check of the full-page route loaded `https://music.youtube.com/` signed out. Invoking its Sign in link reached Google's identifier page, `accounts.google.com/v3/signin/identifier`, with "Sign in to continue to YouTube Music". Nothing was entered. Google may still reject the embedded browser after the identifier step, so that remains part of Gate B.

The host lives in `transport::webview2` and the typed page protocol in `transport::protocol`. `playback::ProviderPlaybackSession` is the contract for #17: load, cue, play, pause, seek and stop, plus generation-tagged events and a terminal error. That file is under #17's path and needs #17's agreement before merge.

### 2. Prove the required account behavior

With the owner present for interactive authorization, test a known entitled Music item. Start the item through the provider's own play control if autoplay is restricted. Do not request credentials in chat and do not save protocol bodies containing cookies, authorization headers, signed URLs or account identifiers.

Use a disposable test playlist where account mutations are needed, with separate owner approval for each write. Playback tests themselves are read-only.

Gate B must establish:

- The selected Music item plays, not merely a catalog page or a public substitute.
- The page has a stable account identifier and a safe way to distinguish signed-out, signed-in and expired states.
- Pause, resume, seek and next-item selection act on the displayed player.
- Playback remains correct while the visible app stays open. If the requirement includes audio after closing or hiding that player's page, record it as unsupported rather than hiding the WebView to force it.
- The app can report delivery details that the player exposes. Everything else is `Unavailable`, including native PCM, sample format, ReplayGain applicability and ASIO/exclusive control.

If the IFrame player cannot establish the required Music account behavior, repeat this gate with a visible full YouTube Music page. Compare both results. Select the smaller route that passes. If neither passes, stop with #15 blocked and leave #16/#17 unstarted. Do not quietly substitute public YouTube playback, a browser launch or a fake transport.

### Gate B result

The owner ran the interactive probe on Windows 11 with WebView2 Runtime 158.0.4370.45 and their own account, on the profile `%LOCALAPPDATA%\Parabolica\WebView2\youtube-music`. The redacted summary is in [webview2-app-windows.json](../implementation/evidence/youtube/webview2-app-windows.json).

- Sign-in: the full YouTube Music page reached Google's sign-in (`accounts.google.com/v3/signin/*`) and identity check (`myaccount.google.com/verification/selfie/precollection`) and signed in. Google did not reject the embedded browser. The session persisted in the profile.
- Navigation bug: right after sign-in, Google redirected four times to `accounts.google.co.id/accounts/SetSID` to set the session on the user's country domain, and the host blocked each hop. The allowlist now admits the `accounts` host of every domain in Google's published list of its domains, and nothing else on those domains.
- Full page: reopening it was signed in at once; a track played (audio at 5.5 s), paused and the next track played.
- IFrame player: reopening the player page on the same profile played `gdgNkorrJRk` (153 s) with `Referer: https://parabolica.desktop/`, reported audio at 4.4 s and closed cleanly.

Both routes pass for the owner's account. The IFrame player is the smaller route, with typed commands and no page scripting, so it is the selected playback route. The full page is used only for sign-in and the session check. Not established: whether the IFrame player applies Premium (no ads) for this account. The page's account identifier on a signed-in profile was confirmed later in the owner's `parabolica.exe` check.

### 3. Fit the proven session into the account lifecycle

The current #14 `AuthFlow` returns a token-like `Secret` that `Account` saves through `CredentialStore`. A pure WebView2 session instead stores cookies in its browser profile. Credential Manager must not contain a second copy of those cookies.

Make one coordinated change to the provider contracts and account registration:

- Add a session kind for OAuth credentials versus a browser-owned profile. Store only a non-secret account/profile reference in Credential Manager for the latter, if one is needed at all.
- Keep cancellation, wrong-account rejection, generation-tagged requests and `SignedOut` events. These parts of #14 still apply.
- On restore, inspect the visible WebView session and publish the observed account state. Do not mark the account connected merely because a profile directory exists.
- On disconnect, stop playback and clear the provider profile's cookies and browsing data using WebView2's documented API. Wait for browser shutdown before deleting any profile files. Verify that a fresh session is signed out. [C][F]
- Keep account lookup off the UI thread and route all browser calls through the UI-owned WebView controller.

This is preferable to exporting WebView cookies into the existing token store. Cookie export would enlarge the credential boundary and bypass the browser's own storage protections.

#### Implemented

- Contracts: `SessionKind` distinguishes `Credential` from `BrowserProfile`. A provider implements `auth::profile::ProfileSession` (`inspect`, `sign_in`, `clear`) and registers it with `Account::with_profile`. The store keeps `StoredCredential::reference`, the account with an empty secret. `AccountStatus` gains `checking` and `reachability` (`Online`, `Offline`, `Restricted`), set from the session check and from `report`.
- Restore inspects the live session: a signed-in profile is `Connected` (and its reference saved if missing), a signed-out profile with a saved reference is `Expired`, a profile signed in to another account than the saved one is `Expired` with `WrongAccount`, and an unreachable service keeps the saved account with its reachability. "Check again" repeats the check.
- Sign-in opens a visible window on `music.youtube.com` in the app's profile. The user signs in on Google's pages. The window closes when the page reports a signed-in account, and closing it or Cancel ends the attempt. A reconnect that signs in to a different account clears the profile and is rejected.
- The session check runs one fixed script after a top-level load of `music.youtube.com`. It reads `ytcfg`'s `LOGGED_IN` and `DATASYNC_ID` and nothing else. The app keeps only `ytm-` plus 128 bits of a SHA-256 digest of the identifier, and shows the account as "Google account" because the page exposes no name without reading its account menu. A consent or sign-in interstitial counts as signed out. Load failures map to `Offline`, and HTTP 403, 429 and 451 to `Restricted`.
- Disconnect removes the reference, then closes the player, calls `ClearBrowsingDataAll`, reloads YouTube Music and requires it to report signed out, waits for `BrowserProcessExited` and deletes the profile folder. Only then does the account emit `SignedOut`. If the reload cannot run because the service is offline, the folder deletion must succeed instead. Google's server-side session is not revoked; it no longer exists on this PC.
- All WebView2 work runs on one STA thread (`transport::browser`) with its own windows and message loop, one WebView at a time, so GPUI's thread never pumps WebView2 messages. A session check, sign-in or disconnect closes the player first. The profile is `<app data>\WebView2\youtube-music`, derived from `LOCALAPPDATA`.

### 4. Expose a narrow contract to #16 and #17

After gates A and B pass, publish the provider support matrix from observed behavior:

- `Playback` and `Seek` only after their live checks pass.
- `AppOwnedPcm` never for a browser-owned route. `Gapless`, native ReplayGain and native output selection remain unsupported there.
- `QualityInspection` only for fields the selected player exposes. Browser output is `Managed by YouTube Music/browser` in the existing signal-path contract.
- Catalog, playlists, likes and lyrics remain undeclared until their own issues implement and verify them.

Give #17 a `ProviderPlaybackSession` interface with cue/play/pause/seek/stop, the provider item identity, generation-tagged events and a terminal error. Do not give it cookies, signed media URLs, a JavaScript evaluation primitive or arbitrary navigation. The provider controller owns WebView lifetime and stops the old backend before local playback resumes. That integration belongs to #17 after #15 and #7 merge, not to the #15 spike.

Give #16 a separate catalog transport interface only after choosing whether it uses the same visible browser session or a separately approved API. Do not infer that a working player authorizes arbitrary background Innertube calls.

#### Implemented

`playback::support()` is the observed matrix:

| Capability | Declared | Basis |
| --- | --- | --- |
| `Playback`, `Seek` | `Public` | Gate A (no account) and Gate B (signed-in profile); a signed-in profile plays as that account |
| `AppOwnedPcm`, `Gapless` | No | The browser decodes and outputs the audio; native ReplayGain, output device, Exclusive and ASIO do not apply |
| `BackgroundPlayback` | No | The player must stay displayed |
| `QualityInspection` | No | The IFrame API exposes no audio codec, bitrate, sample rate or channel count |
| Search, library, playlists, likes, radio, lyrics | No | #16, #18 and #29 |

`playback::route` is `ProviderManaged` with an empty `DeliveryFormat`, so the signal path marks decode and output as managed by YouTube Music. The app shows the output as "Managed by YouTube Music/browser" and the sample format as Unavailable.

`transport::browser::RemotePlaybackSession` implements `ProviderPlaybackSession` for #17. It adds `SessionEvent::Closed`, sent when the user closes the player window, the profile is needed for sign-in, a check or disconnect, or a load replaces a player that stopped. `Closed` carries the closed player's last generation, and a replacement player continues after it, so `RemotePlaybackSession` drops a replaced player's late events instead of unloading the new item. It exposes no cookie, URL, script or navigation.

The entry point in `parabolica.exe` is Settings › Sources & output › YouTube Music › Play from YouTube Music. It accepts a video ID or a YouTube or YouTube Music watch link and opens the official player in its own window ("YouTube Music player - Parabolica", 720×470 at 96 DPI, at least 320×300). Play, Pause/Resume, a seek slider, Stop and Close player drive it. #7's engine, queue and output are not involved. #17 replaces this entry point with queue integration.

Visibility: minimizing the player window pauses playback and restoring does not resume it, following YouTube's rule against playback from a player that is not displayed. Play, Resume and seek in Parabolica restore a minimized player window before they reach the player, and fail if it stays minimized. The app never hides a playing WebView. Navigating elsewhere in Parabolica leaves the player window open and playing, because it is still displayed. Closing the window or quitting the app stops playback.

The Windows app check is in [webview2-app-windows.json](../implementation/evidence/youtube/webview2-app-windows.json): with a disposable `LOCALAPPDATA`, UI Automation drove Connect and Cancel, playback, pause, seek, minimize and disconnect, and WASAPI session peaks of the app's WebView2 processes read 0.305 while playing, 0.678 after seeking and 0.0 while paused or minimized.

### Owner's signed-in app check

On 2026-11-30 the owner ran `parabolica.exe` on the profile signed in during Gate B (`%LOCALAPPDATA%\Parabolica\WebView2\youtube-music`) and confirmed four checks. The redacted record is under `ownerLiveCheck` in [webview2-app-windows.json](../implementation/evidence/youtube/webview2-app-windows.json). No account detail, cookie, token or signed URL was recorded.

1. Restore: at startup, Settings › Sources & output showed "Google account · Connected". The session check read `DATASYNC_ID` from the live signed-in page.
2. Playback: under Play from YouTube Music, an entitled YouTube Music track played, and Pause, Resume and Seek worked.
3. Disconnect: the card changed to "Not connected" and the profile folder was deleted.
4. Reconnect: Connect opened the sign-in window. Signing in passed the regional `accounts.google.co.id/accounts/SetSID` hops, the window closed on its own and the card returned to "Connected".

These checks were confirmed by the owner, not driven through UI Automation. The Session expired state was shown only in the disposable UIA check above, using a disposable reference and a signed-out profile. Premium (no ads) in the IFrame player remains unverified.

## Sources

- [D] [YouTube Data API reference](https://developers.google.com/youtube/data/reference/rest): documented resources cover videos, playlists, channels and related YouTube operations.
- [V] [`videos.list`](https://developers.google.com/youtube/data/reference/rest/v3/videos/list): the `player` part supplies embed HTML; the listed parts are metadata, not an audio-download grant.
- [P] [YouTube IFrame Player API](https://developers.google.com/youtube/iframe_api_reference): video queueing, play, pause, seek and state events.
- [R] [YouTube API Services Required Minimum Functionality](https://developers.google.com/youtube/terms/required-minimum-functionality): WebView identity/`Referer`, minimum player size, visibility and overlay requirements.
- [T] [YouTube API Services Developer Policies](https://developers.google.com/youtube/terms/developer-policies): branding, player modification, audio separation and background-player restrictions.
- [O] [OAuth 2.0 for desktop apps](https://developers.google.com/identity/protocols/oauth2/native-app): system browser and loopback flow for documented API scopes.
- [G] [Google OAuth 2.0 policies](https://developers.google.com/identity/protocols/oauth2/policies): prohibition on developer-controlled embedded OAuth user agents.
- [W] [Develop secure WebView2 apps](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/security) and [WebView2 best practices](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/developer-guide): origin validation, typed messages, user-data-folder lifetime and runtime handling.
- [F] [WebView2 process-related events](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-related-events): process-failure recovery and safe profile cleanup ordering.
- [C] [Clear WebView2 browsing data](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/clear-browsing-data): clearing selected or all profile data, including for sign-out.
- [M] [`windows-webview` crate documentation](https://github.com/microsoft/windows-rs/blob/master/crates/libs/webview/readme.md): WebView2 hosting and the caller-owned parent-window integration.
- [Y] [`ytmusicapi` project documentation](https://github.com/sigma67/ytmusicapi/blob/488dbf31d8f9173331c80375fdc2fb6de6d45f6d/docs/source/index.rst): unofficial browser-request emulation, not supported or endorsed by Google.
- [S] [`ytmusicapi.get_song`](https://github.com/sigma67/ytmusicapi/blob/488dbf31d8f9173331c80375fdc2fb6de6d45f6d/ytmusicapi/mixins/browsing.py): `playabilityStatus`, `streamingData`, format metadata and expiry fields. This is the third-party protocol behavior, not an official access guarantee.
- [B] [YouTube Premium benefits](https://support.google.com/youtube/answer/6308116?hl=en): background-play documentation for YouTube's mobile apps.
- [Q] [YouTube Music audio quality](https://support.google.com/youtubemusic/answer/9076559?hl=en): stated 256 kbps AAC/Opus upper bound.
