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
    if (deleteButton && deleteButton.dataset.confirming !== "true") {
      event.preventDefault();
      deleteButton.dataset.confirming = "true";
      deleteButton.title = "Click again to confirm deletion";
      deleteButton.setAttribute("aria-label", `Confirm ${deleteButton.dataset.deleteLabel}`);
      setTimeout(() => {
        if (!deleteButton.isConnected) return;
        deleteButton.dataset.confirming = "false";
        deleteButton.title = "Delete media";
        deleteButton.setAttribute("aria-label", deleteButton.dataset.deleteLabel);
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

  const mediaPickers = new WeakMap();

  const bindPositionEditor = (editor, script, finish) => {
    const canvas = editor.querySelector("[data-editor-canvas]");
    const media = editor.querySelector("[data-editor-media]");
    const clamp = (value, min, max) => Math.min(max, Math.max(min, value));
    let position;
    const render = (left, top, width, height) => {
      width = clamp(Math.round(width), 1, 100);
      height = clamp(Math.round(height), 1, 100);
      const maxX = Math.floor((100 - width) / 2);
      const maxY = Math.floor((100 - height) / 2);
      const x = clamp(Math.round(left + width / 2 - 50), -maxX, maxX);
      const y = clamp(Math.round(top + height / 2 - 50), -maxY, maxY);
      position = { x, y, width, height };
      media.style.left = `${50 + x - width / 2}%`;
      media.style.top = `${50 + y - height / 2}%`;
      media.style.width = `${width}%`;
      media.style.height = `${height}%`;
    };

    let pointer;
    media.addEventListener("pointerdown", (event) => {
      if (event.button !== 0 || pointer) return;
      const { x, y, width, height } = position;
      pointer = {
        id: event.pointerId,
        x: event.clientX,
        y: event.clientY,
        left: 50 + x - width / 2,
        top: 50 + y - height / 2,
        width,
        height,
        resize: Boolean(event.target.closest("[data-editor-handle]")),
      };
      media.setPointerCapture(event.pointerId);
      event.preventDefault();
    });
    media.addEventListener("pointermove", (event) => {
      if (pointer?.id !== event.pointerId) return;
      const bounds = canvas.getBoundingClientRect();
      if (!bounds.width || !bounds.height) return;
      const dx = (event.clientX - pointer.x) / bounds.width * 100;
      const dy = (event.clientY - pointer.y) / bounds.height * 100;
      const { left, top, width, height } = pointer;
      if (pointer.resize) {
        render(left, top, Math.min(width + dx, 100 - left), Math.min(height + dy, 100 - top));
      } else {
        render(left + dx, top + dy, width, height);
      }
    });
    media.addEventListener("lostpointercapture", (event) => {
      if (pointer?.id === event.pointerId) pointer = undefined;
    });

    const image = editor.querySelector("[data-editor-image]");
    const video = editor.querySelector("[data-editor-video]");
    const audio = editor.querySelector("[data-editor-audio]");
    const insert = editor.querySelector("[data-editor-insert]");
    const status = editor.querySelector("[data-editor-status]");
    const preview = editor.querySelector("[data-editor-preview]");
    const grid = editor.querySelector("[data-media-grid]");
    const selection = editor.querySelector("[data-editor-selection]");
    const nameLabel = editor.querySelector("[data-editor-name]");
    const back = editor.querySelector("[data-media-back]");
    let choice;

    const clearSelection = () => {
      image.removeAttribute("src");
      if (video.hasAttribute("src")) {
        video.removeAttribute("src");
        video.load();
      }
      if (audio.hasAttribute("src")) {
        audio.removeAttribute("src");
        audio.load();
      }
      selection.hidden = true;
      grid.hidden = false;
      choice = undefined;
    };

    grid.addEventListener("click", (event) => {
      const tile = event.target.closest("[data-media-choice]");
      if (!tile) return;
      choice = tile;
      const { kind, name } = tile.dataset;
      const src = mediaUrl(name);
      nameLabel.textContent = name;
      nameLabel.title = name;
      status.hidden = true;
      preview.hidden = kind === "sound";
      audio.hidden = kind !== "sound";
      image.classList.toggle("hidden", kind !== "image");
      video.classList.toggle("hidden", kind !== "video");
      if (kind === "image") image.src = src;
      if (kind === "video") video.src = src;
      if (kind === "sound") audio.src = src;
      render(37, 35, 26, 30);
      grid.hidden = true;
      selection.hidden = false;
      back.focus();
    });

    back.addEventListener("click", () => {
      const tile = choice;
      clearSelection();
      tile?.focus();
    });

    insert.addEventListener("click", () => {
      if (!choice) return;
      const { kind, name } = choice.dataset;
      const { x, y, width, height } = position;
      const placement = kind === "sound" ? "" : `, position: #{x: ${x}, y: ${y}, width: ${width}, height: ${height}}`;
      const call = `overlay.show(#{ ${kind}: ${JSON.stringify(name)}${placement}, duration_ms: 8000 });`;
      const start = script.selectionStart;
      const end = script.selectionEnd;
      const prefix = start > 0 && script.value[start - 1] !== "\n" ? "\n" : "";
      const suffix = end < script.value.length && script.value[end] !== "\n" ? "\n" : "";
      const insertion = prefix + call + suffix;
      status.hidden = false;
      if (script.value.length - (end - start) + insertion.length > script.maxLength) {
        status.textContent = "The script is too long to insert this media.";
        return;
      }
      script.setRangeText(insertion, start, end, "end");
      script.dispatchEvent(new Event("input", { bubbles: true }));
      finish();
    });
    return clearSelection;
  };

  const bindMediaPicker = (dialog, toggle) => {
    const panel = dialog.querySelector("[data-position-editor]");
    const script = dialog.querySelector("[data-handler-script]");
    const heading = panel.querySelector("[data-media-heading]");
    const close = () => {
      panel.hidden = true;
      dialog.removeAttribute("data-media-open");
      toggle.setAttribute("aria-expanded", "false");
      clearSelection?.();
    };
    const clearSelection = panel.querySelector("[data-media-grid]")
      ? bindPositionEditor(panel, script, () => {
          close();
          script.focus();
        })
      : undefined;

    panel.querySelector("[data-media-close]").addEventListener("click", () => {
      close();
      toggle.focus();
    });
    dialog.addEventListener("close", () => {
      if (!dialog.open) close();
    });

    return () => {
      if (!panel.hidden) {
        close();
        return;
      }
      panel.hidden = false;
      dialog.setAttribute("data-media-open", "");
      toggle.setAttribute("aria-expanded", "true");
      for (const video of panel.querySelectorAll("[data-thumbnail-src]")) {
        video.src = video.dataset.thumbnailSrc;
        video.removeAttribute("data-thumbnail-src");
      }
      heading.focus({ preventScroll: true });
      heading.scrollIntoView({ block: "nearest" });
    };
  };

  document.addEventListener("click", (event) => {
    const toggle = event.target.closest("[data-media-toggle]");
    if (!toggle) return;
    const dialog = toggle.closest("[data-handler-editor]");
    if (!mediaPickers.has(dialog)) mediaPickers.set(dialog, bindMediaPicker(dialog, toggle));
    mediaPickers.get(dialog)();
  });
})();
