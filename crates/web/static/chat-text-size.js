(() => {
  const STORAGE_KEY = "rtmp.chatMessageSizePx";
  const DEFAULT_PX = 14;
  const MIN_PX = 10;
  const MAX_PX = 32;
  const STEP_PX = 2;

  function clamp(value) {
    return Math.min(MAX_PX, Math.max(MIN_PX, value));
  }

  function loadSize() {
    try {
      const stored = localStorage.getItem(STORAGE_KEY);
      if (stored === null || stored.trim() === "") return DEFAULT_PX;
      const raw = Number(stored);
      if (Number.isFinite(raw)) {
        return raw;
      }
    } catch {}
    return DEFAULT_PX;
  }

  function saveSize(size) {
    try {
      localStorage.setItem(STORAGE_KEY, String(size));
    } catch {}
  }

  function syncButtons(size) {
    // Keep both buttons interactive at their limits so a click is never lost
    // due to disabled-button styling or stale browser state.
  }

  function applySize(size) {
    document.documentElement.style.setProperty("--chat-message-size", `${size}px`);
    syncButtons(size);
  }

  let currentSize = loadSize();
  applySize(currentSize);

  document.addEventListener("DOMContentLoaded", () => {
    syncButtons(currentSize);
  });

  document.addEventListener("click", (event) => {
    const target = event.target;
    if (!(target instanceof Element)) return;
    const button = target.closest("[data-chat-size-step]");
    if (!button) return;
    const step = Number(button.getAttribute("data-chat-size-step"));
    if (!Number.isFinite(step) || step === 0) return;
    const next = clamp(currentSize + step * STEP_PX);
    if (next === currentSize) {
      syncButtons(currentSize);
      return;
    }
    currentSize = next;
    saveSize(currentSize);
    applySize(currentSize);
  });
})();
