# ReplayGain playback

Issue #11 adds ReplayGain to real playback: Off, Track, Album and Auto modes, preamps, peak protection, an explicit choice between App library analysis and file tags, and explicit FLAC tag writes. This document records what was implemented and how it was verified on Windows 11. Automated checks, native app observations and the foobar2000 round trip are kept in separate sections.

## Entry points

- Settings › ReplayGain sets the mode, the analysis source (App library or File tags), the preamp with and without ReplayGain data, peak protection (Off, Peak-aware attenuation, True-peak protection) and the protection ceiling. It also shows the current track's status and compares both sources for the playing file.
- The player bar shows a compact label such as `RG Album · -10.3 dB`, `RG Track · -1.3 dB · Protected`, `RG Track · +12.9 dB · Clip risk` or `RG Track · Stale`. It is hidden when the mode is Off.
- The ReplayGain scanner has **Write tags to FLAC files** for a saved or previewed scan. It shows a review of current and proposed values, writes through verified backup-and-replace, defers files that are open in the player and offers **Retry unfinished**.

## Behavior

- Album mode applies one gain and one peak bound across the album, so inter-track loudness differences are preserved. Auto uses album mode for an ordered single-album queue and track mode for shuffled or mixed queues. Album mode never substitutes track gain.
- Missing or stale data plays at 0 dB plus the without-ReplayGain preamp, and the status says why. App library analysis is checked against the scanner's full-file fingerprint before use. Playback never falls back from one source to the other.
- Peak-aware attenuation lowers gain so the measured peak stays within the ceiling. True-peak protection applies the same bound and adds a limiter at the ceiling. With protection Off the requested gain is applied and the UI reports clipping risk when the peak would exceed 0 dBFS.
- Live setting changes ramp over 10 ms. Scanning, saving and writing tags never change the playback mode.
- Tag writes use conventional `REPLAYGAIN_TRACK_GAIN`, `REPLAYGAIN_TRACK_PEAK`, `REPLAYGAIN_ALBUM_GAIN` and `REPLAYGAIN_ALBUM_PEAK` Vorbis comments in foobar2000's format (`-11.06 dB`, `0.399994`). After a verified write the App library analysis is retargeted to the new file signature, so it stays valid.

## Fixes made during Windows verification

Windows verification found three defects in the initial implementation (`bd507ab`). Each fix is a separate commit on this branch.

1. `08a8735` Settings changes were built from the last published queue snapshot. A second click before the worker published the first overwrote it. `settings_replaygain_controls_update_queue_settings_and_persist` failed on every Windows run (`preamp_with_rg` stayed 0). The queue worker now applies each change to its current settings in order.
2. `dd065f0` Settings › ReplayGain showed "ReplayGain settings cannot be saved without the library database" until the queue worker published its first snapshot, then removed it and shifted the controls. A click during the shift was lost, so the same test still failed in 3 of 5 full desktop runs. The warning now waits for the queue to be ready. Six consecutive full desktop runs then passed.
3. `f4d3804` With Peak-aware attenuation or True-peak protection active, Settings also showed "Clipping risk ... while peak protection is Off" and the player bar said `Clip risk` instead of `Protected`. The audio was already correct. Clipping risk is now reported only with protection Off, against 0 dBFS. New assertions in `handles_silence_missing_peak_stale_and_unprotected_clipping_risk` and `album_mode_uses_one_album_bound_preserving_inter_track_differences` fail on the old logic.

## Automated Windows MSVC checks

Host: Windows 11 Pro build 26300, Rust/Cargo 1.99.0, `x86_64-pc-windows-msvc`, ASIO SDK from `scripts/setup-asio.ps1`, `CARGO_TARGET_DIR=C:\Users\doubl\.cargo-targets\parabolica-issue11`. Final run on `f4d3804`:

```powershell
cargo metadata --locked --format-version 1 > $null       # passed
cargo fmt --all --check                                   # passed
cargo clippy --workspace --all-targets --locked -- -D warnings   # passed
cargo test --workspace --locked                           # 442 passed, 0 failed, 1 ignored, 46 test binaries
cargo build -p parabolica-desktop --locked                # passed
```

The ignored test is `credentials::tests::child_process_check`, which its parent test runs in a child process. The first run on `bd507ab` passed metadata, fmt, clippy and build; tests stopped at the desktop crate with 182 passed and 1 failed (fix 1). After the test runs, `cmdkey /list:Parabolica*` listed only the 12 entries from 2026-11-08 and 2026-11-12. The test runs left none.

## Native Windows 11 checks

These checks ran the real debug `parabolica.exe` and drove it through Windows UI Automation, the tree Narrator reads. They are separate from the headless GPUI tests above.

- Binaries: SHA-256 `efda420a536edb8457b250b7ec813fa3e201c69662d712d24dbd1927fa4e682f` (built at `dd065f0`) for most checks, and `d3ca8f3228aec52d029637dcbb3edde10fe946002331acc36531263c49d692a1` (built at `f4d3804`) for the protection UI and stale re-checks.
- Data: a new disposable `LOCALAPPDATA` folder. The real `%LOCALAPPDATA%\Parabolica`, music library, default audio device and Windows volume were not touched.
- Fixtures: 60 s loops made with FFmpeg from `loud-44100.flac`, `quiet-96000.flac` and `gated-48000.flac` (album "Issue11 loop album", same disc/track numbers), plus a synthetic 60 s `crest-48000.flac` in its own album: a 0.02 amplitude 1 kHz tone with 1 ms bursts at 0.92 every 2 s. Its scan is +12.87 dB, peak 0.920013, so the gain path exceeds full scale. No fixture album could reach the ceiling even with +15 dB preamp.
- Output: WASAPI Shared, 48 kHz, "DAC (FiiO Q series)", as shown in the player bar. App volume was set to 0.25 through the Volume slider's UIA RangeValue so the test tones stayed quiet.
- Measurement: `IAudioMeterInformation::GetPeakValue` on the `parabolica.exe` audio session, sampled every 50 ms for 3 to 6 s per state. Expected value = source sample peak × 10^(applied dB / 20) × 0.25, using the gains as displayed with two decimals. App library gains keep full precision, so differences up to 0.005 dB (0.06%) are display rounding. Each continuous-tone window had a non-zero reading in every sample. This shows no gap longer than the sampling interval; it is not an underrun counter.

### Scan, save and settings

1. Added the disposable folder through the native folder picker. The album was indexed.
2. In ReplayGain, selected the album, chose Scan as one album (Sample peak), reviewed, accepted, scanned and saved to App library. Result: album -10.29 dB, peak 0.399994. Tracks: loud -11.06 dB (0.399994), quiet +14.98 dB (0.019989), gated -7.95 dB (0.299988).
3. Settings › ReplayGain still showed mode Off after scanning and saving. UIA exposed every control: Mode (Off, Track, Album, Auto), Analysis source (App library, File tags), both preamp rows with decrease, increase and reset buttons and their values, Peak protection (Off, Peak-aware attenuation, True-peak protection), Protection ceiling (0.0, -0.5, -1.0, -2.0 dBFS), Current track and Source comparison.
4. After closing and reopening the app, mode, source, protection and ceiling were restored. App volume was not restored (1.0 after restart).

### Live mode changes on the loop album

All rows are live changes during playback, with the status line and player bar label read through UIA at the same time.

| Track | Setting | Status shown | Measured peak | Expected |
| --- | --- | --- | --- | --- |
| loud | Off | Bypassed, label hidden | 0.100001 | 0.099999 |
| quiet | Off | Bypassed | 0.005001 | 0.004997 |
| loud | Album | Applied -10.29 dB, `RG Album · -10.3 dB` | 0.030569 | 0.030584 |
| loud | Track | Applied -11.06 dB, `RG Track · -11.1 dB` | 0.027989 | 0.027989 |
| loud | Auto, ordered | Effective Album, Ordered album | 0.030569 | 0.030584 |
| loud | Auto, shuffle on | Effective Track, Mixed queue | 0.027989 | 0.027989 |
| loud | Auto, shuffle off | Effective Album, Ordered album | 0.030569 | 0.030584 |
| quiet | Album | Applied -10.29 dB | 0.001529 | 0.001528 |
| quiet | Track | Applied +14.98 dB, `RG Track · +15.0 dB` | 0.028071 | 0.028037 |
| gated | Track | Applied -7.95 dB | 0.030026 | 0.030029 |
| loud | Track, preamp +5 dB | Requested and applied -6.06 dB | 0.049773 | 0.049773 |
| loud | Track, preamp reset | Applied -11.06 dB | 0.027989 | 0.027989 |

Album mode kept the loud/quiet ratio at 20.0 (0.030569 / 0.001529), the same as Off (0.100001 / 0.005001). Five rapid UIA clicks on the preamp increase button all applied.

### Peak protection on the crest track

The base tone and the bursts are reported separately: the median is the 0.02 tone and the maximum is a burst.

| Setting | Status and label | Tone | Burst | Expected tone / burst |
| --- | --- | --- | --- | --- |
| Peak-aware, 0.0 dBFS | Attenuated 12.15 dB, applied +0.72 dB, `Protected` | 0.005432 | 0.250000 | 0.005432 / 0.2500 |
| Peak-aware, -2.0 dBFS | Attenuated 14.15 dB, applied -1.28 dB, `Protected` | 0.004315 | 0.198582 | 0.004315 / 0.1986 |
| True-peak, -2.0 dBFS | Same bound, "True-peak limiter active at -2.0 dBFS ceiling." | 0.004315 | 0.198582 | 0.004315 / 0.1986 |
| Off (allow clipping) | Applied +12.87 dB, clipping-risk warning, `Clip risk` | 0.021999 | 1.012521 | 0.022002 / 1.0121 |

Protection kept bursts at the ceiling times the app volume. With protection Off the burst exceeded full scale (1.0125 at volume 0.25), as Off allows. The first binary showed the clipping-risk warning in all three protected states; the `f4d3804` binary shows it only for Off.

The stale path was checked by remuxing `crest-48000.flac` with an extra comment outside the app and setting the without-ReplayGain preamp to -3 dB. Source comparison showed "App library: Stale (Scan is stale)", the label read `RG Track · Stale`, applied gain was -3.00 dB and the tone measured 0.003538 (expected 0.003540).

### FLAC tag write while playing

From the saved album scan, **Write tags to FLAC files** showed "3 to write" with `Current: None -> Proposed: ...` for each track. **Write FLAC tags** ran while `quiet-96000 loop` was playing:

- Result: "2 written · 1 deferred · 0 failed". Loud and gated showed "Written (backup saved)". Quiet showed "Deferred: File is open in the player; stop playback and retry", and its SHA-256 was unchanged.
- Pausing was not enough; Retry still deferred the paused file. After Clear queue stopped playback, **Retry unfinished** gave "1 written · 0 deferred · 0 failed".
- The three backups under `<app data>\replaygain-tag-backups\` matched the original file SHA-256 values exactly. FFmpeg decoded-PCM MD5 matched between each backup and its rewritten file.
- The scan stayed "Ready · Saved in app library". Playing the album afterwards showed App library and File tags with the same values, no difference warning and status Applied from App library (0.030569). Switching to File tags applied the written -10.29 dB (0.030584).
- The mode stayed Track, as set before the write.

## foobar2000 round trip

foobar2000 v2.26 preview 2025-12-09 (x64) was already installed. To leave its profile untouched, the program folder was copied to a disposable folder with `portable_mode_enabled`. It was driven through UIA.

### Parabolica to foobar2000

The three Parabolica-tagged loop files were added to foobar2000. Its Properties › ReplayGain tab showed:

| File | Track gain | Track peak | Album gain | Album peak |
| --- | --- | --- | --- | --- |
| loud-44100 loop | -11.06 dB | 0.399994 | -10.29 dB | 0.399994 |
| quiet-96000 loop | +14.98 dB | 0.019989 | -10.29 dB | 0.399994 |
| gated-48000 loop | -7.95 dB | 0.299988 | -10.29 dB | 0.399994 |

These match the values Parabolica wrote and the fields read back with mutagen.

### foobar2000 to Parabolica

foobar2000 scanned fresh copies of the three original fixtures with ReplayGain › Scan as a single album and wrote tags with Update File Tags:

| File | Track gain | Track peak | Album gain | Album peak |
| --- | --- | --- | --- | --- |
| loud-44100 | -11.06 dB | 0.399994 | -9.90 dB | 0.399994 |
| quiet-96000 | +15.03 dB | 0.019989 | -9.90 dB | 0.399994 |
| gated-48000 | -7.95 dB | 0.299988 | -9.90 dB | 0.399994 |

The copies were added to the Parabolica library. With File tags selected and no App library scan, the comparison showed "App library: Not scanned" and "File tags: Track +15.03 dB (peak 0.019989) · Album -9.90 dB (peak 0.399994)" for quiet, and playback used the file tags. A sampler that paired each meter reading with the player bar's title gave:

| Setting | loud | quiet |
| --- | --- | --- |
| File tags, Album (-9.90 dB) | 0.031989 (expected 0.031988) | 0.001600 (expected 0.001599) |
| File tags, Track | 0.027990 (-11.06 dB) | 0.028220 (+15.03 dB, expected 0.028199) |
| App library, Track | 0.027989 (-11.06 dB) | 0.028071 (+14.98 dB) |

Parabolica then scanned the same copies as one album and saved them to App library: album -9.90 dB, quiet +14.98 dB. On quiet the comparison listed both sources and showed "App library and file tags differ for this track." The quiet difference (+15.03 versus +14.98 dB) is within the 0.1 dB foobar2000 tolerance recorded for #10, and it shows in the measured peaks above. Loud and gated agree. A misparsed first foobar2000 command line added and briefly played these copies before the scan.

## Not verified and known limits

- No ASIO or WASAPI Exclusive playback was tested; all native checks used WASAPI Shared.
- The meter readings show steady levels with no missing samples at 50 ms resolution. They do not prove the absence of short underruns. Narrator was not run manually, and DPI scaling was not checked.
- UIA Select on a ceiling radio did nothing while the radio sat under the player bar at the default window size; the hit test returned the Player group. Maximizing the window brought it into view and Select worked. #10 recorded the same accessibility pattern for scanner history.
- App volume is not restored after restart.
- The disposable foobar2000 copy triggered a Windows Firewall prompt. Cancelling it left two inbound Block rules for that copy's path (`TCP Query User{D019E950-A51D-4147-B3E8-16601E0F0075}...` and `UDP Query User{E4BC542E-DBF9-470B-A42B-6AC6B392EB87}...`). Removing them needs elevation and was not done.
