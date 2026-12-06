(() => {
  if (window.rtmpAlertsLoaded) return;
  window.rtmpAlertsLoaded = true;
  const key = new URLSearchParams(location.search).get("key");
  const mediaUrl = (name) => {
    const url = new URL("/api/alerts/media", location.origin);
    url.searchParams.set("name", name);
    if (key) url.searchParams.set("key", key);
    return url.href;
  };

  // One player per surface keeps image, text and audio on the same timeline.
  const player = (stage) => {
    const queue = [];
    let stopped = false;
    let timer;
    let audio;
    let video;
    let generation = 0;
    const clear = () => {
      generation += 1;
      clearTimeout(timer);
      if (audio) { audio.pause(); audio.removeAttribute("src"); audio.load(); audio = null; }
      if (video) { video.pause(); video.removeAttribute("src"); video.load(); video = null; }
      stage.replaceChildren();
    };
    const next = () => {
      clear();
      const alert = queue.shift();
      if (!alert || stopped) return;
      const position = alert.position ?? { x: 0, y: 0, width: 100, height: 100 };
      const content = document.createElement("div");
      content.style.cssText = `position:absolute;left:${50 + position.x}%;top:${50 + position.y}%;transform:translate(-50%, -50%);width:${position.width}%;height:${position.height}%;display:flex;flex-direction:column;align-items:center;justify-content:center;overflow:hidden`;
      stage.append(content);
      if (alert.image) {
        const img = document.createElement("img");
        img.src = mediaUrl(alert.image);
        img.alt = "";
        img.style.cssText = `width:100%;height:${alert.video ? (alert.text ? 35 : 50) : alert.text ? 65 : 100}%;object-fit:contain;object-position:center;flex-shrink:0`;
        content.append(img);
      }
      if (alert.video) {
        video = document.createElement("video");
        video.src = mediaUrl(alert.video);
        video.playsInline = true;
        video.style.cssText = `width:100%;height:${alert.image ? (alert.text ? 35 : 50) : alert.text ? 65 : 100}%;object-fit:contain;object-position:center;flex-shrink:0`;
        content.append(video);
        const currentGeneration = generation;
        video.play().catch(() => {
          if (stopped || generation !== currentGeneration) return;
          const status = document.createElement("small");
          status.className = "text-xl";
          status.textContent = "Video unavailable. Check the media file and browser playback permissions.";
          content.append(status);
        });
      }
      if (alert.text) {
        const text = document.createElement("div");
        text.textContent = alert.text;
        text.style.cssText = `box-sizing:border-box;width:80%;max-height:25%;overflow:hidden;white-space:pre-wrap;overflow-wrap:anywhere;text-align:center;flex-shrink:0`;
        content.append(text);
      }
      if (alert.sound) {
        audio = new Audio(mediaUrl(alert.sound));
        const currentGeneration = generation;
        audio.play().catch(() => {
          if (stopped || generation !== currentGeneration) return;
          const status = document.createElement("small");
          status.className = "text-xl";
          status.textContent = "Audio unavailable. Check the media file and browser audio permissions.";
          content.append(status);
        });
      }
      timer = setTimeout(next, alert.duration_ms);
    };
    return {
      push(alert) { if (!stopped) { queue.push(alert); next(); } },
      stop() { stopped = true; queue.length = 0; clear(); },
    };
  };

  if (document.body.hasAttribute("data-alert-overlay")) {
    const playback = player(document.getElementById("alert-stage"));
    const url = new URL("/api/alerts/events", location.origin);
    if (key) url.searchParams.set("key", key);
    const events = new EventSource(url);
    events.addEventListener("alert", (event) => {
      try { playback.push(JSON.parse(event.data)); } catch (error) { console.error(error); }
    });
    window.addEventListener("pagehide", () => { events.close(); playback.stop(); }, { once: true });
  }

  document.addEventListener("change", (event) => {
    if (event.target.matches("[data-media-form] input[type=file]") && event.target.files.length) {
      event.target.form.requestSubmit();
    }
  });

  document.addEventListener("submit", async (event) => {
    const form = event.target.closest("[data-media-form]");
    if (!form) return;
    const deleteButton = event.submitter?.closest("[data-delete-media]");
    if (deleteButton && deleteButton.dataset.confirmed !== "true") {
      event.preventDefault();
      deleteButton.dataset.confirmed = "true";
      deleteButton.title = "Click again to confirm deletion";
      deleteButton.setAttribute("aria-label", `Confirm ${deleteButton.dataset.deleteLabel}`);
      deleteButton.classList.add("border-destructive", "bg-destructive/20", "text-red-300");
      setTimeout(() => {
        if (!deleteButton.isConnected) return;
        deleteButton.dataset.confirmed = "false";
        deleteButton.title = "Delete media";
        deleteButton.setAttribute("aria-label", deleteButton.dataset.deleteLabel);
        deleteButton.classList.remove("border-destructive", "bg-destructive/20", "text-red-300");
      }, 2500);
      return;
    }
    event.preventDefault();
    const library = form.closest("[data-media-library]");
    if (library.hasAttribute("aria-busy")) return;
    const status = library.querySelector("[data-media-status]");
    const body = new FormData(form);
    library.setAttribute("aria-busy", "true");
    status.classList.remove("hidden", "text-destructive");
    status.textContent = form.querySelector("input[type=file]") ? "Uploading media…" : "Updating media…";
    library.querySelectorAll("button, input").forEach(control => { control.disabled = true; });
    try {
      const response = await fetch(form.action, { method: "POST", body });
      if (!response.ok) throw new Error(await response.text() || "Could not update media.");
      const template = document.createElement("template");
      template.innerHTML = await response.text();
      const replacement = template.content.firstElementChild;
      if (!replacement?.matches("[data-media-library]")) throw new Error("Could not refresh the media library.");
      library.replaceWith(replacement);
    } catch (error) {
      status.textContent = error.message;
      status.classList.add("text-destructive");
    } finally {
      library.removeAttribute("aria-busy");
      library.querySelectorAll("button, input").forEach(control => { control.disabled = false; });
      form.reset();
    }
  });

  document.addEventListener("click", async (event) => {
    const editPosition = event.target.closest("[data-edit-position]");
    if (editPosition) {
      const library = editPosition.closest("[data-media-library]");
      const item = editPosition.closest("[data-media-item]");
      const editor = library.querySelector("[data-position-editor]");
      const media = editor.querySelector("[data-editor-media]");
      const image = editor.querySelector("[data-editor-image]");
      const video = editor.querySelector("[data-editor-video]");
      editor.dataset.mediaName = item.dataset.mediaName;
      editor.dataset.mediaType = item.dataset.mediaType;
      editor.querySelector("[data-editor-title]").textContent = `Position ${item.dataset.mediaName}`;
      const src = item.dataset.mediaUrl;
      image.classList.toggle("hidden", item.dataset.mediaType !== "image");
      video.classList.toggle("hidden", item.dataset.mediaType !== "video");
      video.pause();
      if (item.dataset.mediaType === "image") image.src = src;
      else if (item.dataset.mediaType === "video") { video.src = src; video.load(); }
      editor.classList.remove("hidden");
      editor.classList.add("flex");
      media.style.left = "37.5%";
      media.style.top = "35%";
      media.style.width = "25%";
      media.style.height = "30%";
      editor.querySelector("[data-editor-status]").textContent = "";
      editor.updatePosition?.(37.5, 35, 25, 30);
      editor.scrollIntoView({ behavior: "smooth", block: "nearest" });
      return;
    }

    const closeEditor = event.target.closest("[data-editor-close]");
    if (closeEditor) {
      const editor = closeEditor.closest("[data-position-editor]");
      editor.classList.add("hidden");
      editor.classList.remove("flex");
      editor.querySelector("[data-editor-video]").pause();
      return;
    }

    const copyPosition = event.target.closest("[data-editor-copy]");
    if (copyPosition) {
      const editor = copyPosition.closest("[data-position-editor]");
      try {
        await navigator.clipboard.writeText(editor.querySelector("[data-editor-snippet]").textContent);
        editor.querySelector("[data-editor-status]").textContent = "Script copied.";
        copyPosition.textContent = "Copied";
        setTimeout(() => { if (copyPosition.isConnected) copyPosition.textContent = "Copy script"; }, 1500);
      } catch {
        editor.querySelector("[data-editor-status]").textContent = "Clipboard unavailable. Select and copy the script above.";
      }
      return;
    }

    const copy = event.target.closest("[data-copy-overlay], [data-copy-script]");
    if (copy) {
      const label = copy.dataset.originalLabel ?? copy.textContent;
      copy.dataset.originalLabel = label;
      try {
        const text = copy.dataset.copyScript ?? new URL(copy.dataset.copyOverlay, location.origin).href;
        await navigator.clipboard.writeText(text);
        const copyIcon = copy.querySelector("[data-copy-icon]");
        const checkIcon = copy.querySelector("[data-check-icon]");
        if (copyIcon && checkIcon) {
          copyIcon.classList.add("hidden");
          checkIcon.classList.remove("hidden");
          copy.classList.add("border-emerald-500/50", "text-emerald-400");
          copy.setAttribute("aria-label", `Copied script for ${copy.dataset.mediaName ?? "media"}`);
          setTimeout(() => {
            if (!copy.isConnected) return;
            copyIcon.classList.remove("hidden");
            checkIcon.classList.add("hidden");
            copy.classList.remove("border-emerald-500/50", "text-emerald-400");
            copy.setAttribute("aria-label", copy.dataset.originalAriaLabel);
          }, 1500);
        } else {
          copy.textContent = "Copied";
          setTimeout(() => { if (copy.isConnected) copy.textContent = label; }, 1500);
        }
      } catch {
        const status = copy.closest("[data-media-library]").querySelector("[data-media-status]");
        status.classList.remove("hidden");
        status.textContent = "Clipboard unavailable in this browser. Open the OBS overlay to copy its URL, or use the script example below.";
      }
      return;
    }
  });

  const mediaLibrary = (library) => {
    if (!library || library.dataset.positionEditorBound) return;
    library.dataset.positionEditorBound = "true";
    const editor = library.querySelector("[data-position-editor]");
    const canvas = editor.querySelector("[data-editor-canvas]");
    const media = editor.querySelector("[data-editor-media]");
    const clamp = (value, min, max) => Math.min(max, Math.max(min, value));
    const render = (left, top, width, height) => {
      width = clamp(Math.round(width), 1, 100);
      height = clamp(Math.round(height), 1, 100);
      left = clamp(Math.round(left), 0, 100 - width);
      top = clamp(Math.round(top), 0, 100 - height);
      media.style.left = `${left}%`;
      media.style.top = `${top}%`;
      media.style.width = `${width}%`;
      media.style.height = `${height}%`;
      // Derive center offsets from the rectangle's top-left. These are the
      // exact integer values accepted by AlertPosition validation.
      const x = Math.round(left + width / 2 - 50);
      const y = Math.round(top + height / 2 - 50);
      // Center offsets are half-step values for odd sizes; moving the rectangle
      // inward by one percent ensures the rounded integer script still fits.
      const safeX = 2 * Math.abs(x) + width > 100 ? x - Math.sign(x) : x;
      const safeY = 2 * Math.abs(y) + height > 100 ? y - Math.sign(y) : y;
      const position = `x: ${safeX}, y: ${safeY}, width: ${width}, height: ${height}`;
      editor.querySelector("[data-editor-values]").textContent = position;
      const kind = editor.dataset.mediaType;
      const name = editor.dataset.mediaName.replaceAll("\\", "\\\\").replaceAll('"', '\\"');
      editor.querySelector("[data-editor-snippet]").textContent =
        `overlay.show(#{ ${kind}: "${name}", position: #{${position}}, duration_ms: 8000 });`;
    };
    const readRect = () => {
      const rect = media.getBoundingClientRect();
      const bounds = canvas.getBoundingClientRect();
      return {
        left: (rect.left - bounds.left) / bounds.width * 100,
        top: (rect.top - bounds.top) / bounds.height * 100,
        width: rect.width / bounds.width * 100,
        height: rect.height / bounds.height * 100,
      };
    };
    editor.updatePosition = render;
    let pointer = null;
    media.addEventListener("pointerdown", (event) => {
      if (event.target.closest("[data-editor-handle]")) return;
      pointer = { id: event.pointerId, x: event.clientX, y: event.clientY, rect: readRect(), resize: false };
      media.setPointerCapture(event.pointerId);
      event.preventDefault();
    });
    media.querySelector("[data-editor-handle]").addEventListener("pointerdown", (event) => {
      pointer = { id: event.pointerId, x: event.clientX, y: event.clientY, rect: readRect(), resize: true };
      media.setPointerCapture(event.pointerId);
      event.preventDefault();
      event.stopPropagation();
    });
    media.addEventListener("pointermove", (event) => {
      if (!pointer || pointer.id !== event.pointerId) return;
      const bounds = canvas.getBoundingClientRect();
      const dx = (event.clientX - pointer.x) / bounds.width * 100;
      const dy = (event.clientY - pointer.y) / bounds.height * 100;
      if (pointer.resize) render(pointer.rect.left, pointer.rect.top, pointer.rect.width + dx, pointer.rect.height + dy);
      else render(pointer.rect.left + dx, pointer.rect.top + dy, pointer.rect.width, pointer.rect.height);
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) {
      media.addEventListener(type, () => { pointer = null; });
    }
  };
  const bindEditors = () => document.querySelectorAll("[data-media-library]").forEach(mediaLibrary);
  bindEditors();
  const observer = new MutationObserver(bindEditors);
  observer.observe(document.body, { childList: true, subtree: true });
})();
