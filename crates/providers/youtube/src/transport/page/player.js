"use strict";
// Bridges the official YouTube IFrame player to the native host. It accepts only the typed
// commands in `transport::protocol` and reports only player state, position and error codes.
(() => {
  const host = window.chrome && window.chrome.webview;
  if (!host) return;

  const STATES = { "-1": "unstarted", 0: "ended", 1: "playing", 2: "paused", 3: "buffering", 5: "cued" };
  const VIDEO_ID = /^[A-Za-z0-9_-]{11}$/;
  const PROGRESS_MS = 250;

  let generation = 0;
  // The sequence of the last command applied, so the host can tell which events follow it.
  let handled = 0;
  let player = null;
  let ready = false;
  let pending = null;
  let progressTimer = null;

  const post = (message) => host.postMessage(Object.assign({ generation, handled }, message));
  const seconds = (value) => (Number.isFinite(value) && value >= 0 ? value : 0);
  const snapshot = () => ({
    position: seconds(player.getCurrentTime()),
    duration: seconds(player.getDuration()),
  });

  function stopProgress() {
    if (progressTimer !== null) {
      clearInterval(progressTimer);
      progressTimer = null;
    }
  }

  function startProgress() {
    stopProgress();
    progressTimer = setInterval(() => post(Object.assign({ event: "progress" }, snapshot())), PROGRESS_MS);
  }

  function apply(command) {
    handled = command.sequence;
    switch (command.command) {
      case "load":
      case "cue": {
        if (!VIDEO_ID.test(command.videoId) || !Number.isSafeInteger(command.generation)) return;
        stopProgress();
        generation = command.generation;
        const options = { videoId: command.videoId, startSeconds: seconds(command.startSeconds) };
        if (command.command === "load") player.loadVideoById(options);
        else player.cueVideoById(options);
        return;
      }
      case "play": return player.playVideo();
      case "pause": return player.pauseVideo();
      case "seek": return player.seekTo(seconds(command.seconds), true);
      case "stop":
        stopProgress();
        return player.stopVideo();
    }
  }

  host.addEventListener("message", (event) => {
    const command = event.data;
    if (!command || typeof command !== "object" || typeof command.command !== "string") return;
    if (!Number.isSafeInteger(command.sequence) || command.sequence < 0) return;
    const starts = command.command === "load" || command.command === "cue";
    if (!starts && command.generation !== generation) return;
    if (!ready) {
      if (starts) pending = command;
      return;
    }
    apply(command);
  });

  window.onYouTubeIframeAPIReady = () => {
    player = new YT.Player("player", {
      width: "100%",
      height: "100%",
      playerVars: { playsinline: 1, origin: window.location.origin },
      events: {
        onReady: () => {
          ready = true;
          post({ event: "ready" });
          if (pending) {
            const command = pending;
            pending = null;
            apply(command);
          }
        },
        onStateChange: (event) => {
          const state = STATES[event.data];
          if (!state) return;
          if (state === "playing") startProgress();
          else stopProgress();
          post(Object.assign({ event: "state", state }, snapshot()));
        },
        onError: (event) => {
          stopProgress();
          post({ event: "error", code: Number(event.data) || 0 });
        },
      },
    });
  };

  const api = document.createElement("script");
  api.src = "https://www.youtube.com/iframe_api";
  api.onerror = () => post({ event: "apiUnavailable" });
  document.head.appendChild(api);
})();
