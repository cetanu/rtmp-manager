customElements.define("rtmp-preview", class extends HTMLElement {
  connectedCallback() {
    // Topcoat can connect an empty element before morphing its children.
    queueMicrotask(() => {
      if (this.isConnected && !this.cleanup) this.mount();
    });
  }

  mount() {
    if (this.cleanup) return;
    const root = this;
    // Browser media and Shaka APIs are outside Topcoat's runtime vocabulary.
    const video = root.querySelector("video");
    if (!video) return;

    let player = null;
    let previewReady = false;
    let retryTimer = null;

    function detachPreview() {
      if (retryTimer) {
        clearTimeout(retryTimer);
        retryTimer = null;
      }
      if (!player) return;
      const detached = player;
      player = null;
      root.previewTeardown = Promise.resolve(root.previewTeardown)
        .then(() => detached.destroy())
        .catch(error => console.error("Shaka preview cleanup failed.", error));
    }

    function retryPreview() {
      if (retryTimer || !previewReady) return;
      retryTimer = setTimeout(() => {
        retryTimer = null;
        if (previewReady) attachPreview();
      }, 1000);
    }

    async function attachPreview() {
      if (player || retryTimer) return;
      const { shaka } = window;
      shaka.polyfill.installAll();
      if (!shaka.Player.isBrowserSupported()) {
        console.error("This browser does not support Shaka preview playback.");
        return;
      }

      const current = new shaka.Player();
      player = current;
      current.configure({
        manifest: { hls: { liveSegmentsDelay: 8 } },
        streaming: { rebufferingGoal: 6 },
      });
      const recover = error => {
        if (player !== current) return;
        console.error("Shaka preview playback failed.", error);
        detachPreview();
        retryPreview();
      };
      current.addEventListener("error", event => {
        if (event.detail.severity === shaka.util.Error.Severity.CRITICAL) {
          recover(event.detail);
        }
      });

      try {
        await root.previewTeardown;
        if (player !== current) return;
        await current.attach(video);
        if (player !== current) return;
        await current.load(`/api/preview/index.m3u8?started=${Date.now()}`);
        if (player === current) video.play().catch(() => {});
      } catch (error) {
        recover(error);
      }
    }

    let lastSignature = null;
    const refresh = () => {
      const status = root.querySelector("[data-preview-state]");
      if (!status) return;
      const signature = status.dataset.previewState;
      if (signature === lastSignature) return;
      lastSignature = signature;
      previewReady = signature === "preview_ready" || signature === "live";
      if (previewReady) attachPreview();
      else detachPreview();
    };
    const observer = new MutationObserver(refresh);
    observer.observe(root, { childList: true, attributes: true, subtree: true });
    this.cleanup = () => {
      observer.disconnect();
      detachPreview();
    };
    refresh();
  }

  disconnectedCallback() {
    this.cleanup?.();
    this.cleanup = null;
  }
});
