(() => {
  const pad = (value) => String(value).padStart(2, "0");
  const formatRemaining = (endsAt) => {
    const secs = Math.max(0, Math.floor((endsAt - Date.now()) / 1000));
    return `${pad(Math.floor(secs / 60))}:${pad(secs % 60)}`;
  };
  const tickCountdowns = () => {
    document.querySelectorAll("[data-pomodoro-countdown]").forEach((el) => {
      const endsAt = Number(el.dataset.endsAt || 0);
      if (!Number.isFinite(endsAt) || endsAt <= 0) return;
      const text = formatRemaining(endsAt);
      if (el.textContent !== text) el.textContent = text;
    });
  };

  const scrollToLatest = () => {
    const messages = document.getElementById("chat-overlay-messages");
    if (!messages) return;
    const reversed = getComputedStyle(messages).flexDirection === "column-reverse";
    const wrapper = document.getElementById("chat-overlay-wrapper");
    wrapper.scrollTop = reversed ? 0 : wrapper.scrollHeight;
  };
  const scheduleScroll = () => window.requestAnimationFrame(scrollToLatest);
  const wrapper = document.getElementById("chat-overlay-wrapper");
  if (wrapper) {
    const observer = new ResizeObserver(scheduleScroll);
    observer.observe(wrapper);
    const observeMessages = () => {
      observer.disconnect();
      observer.observe(wrapper);
      const messages = document.getElementById("chat-overlay-messages");
      if (messages) observer.observe(messages);
      scheduleScroll();
    };
    new MutationObserver(observeMessages).observe(wrapper, { childList: true });
    observeMessages();
    wrapper.addEventListener("load", scheduleScroll, true);
    window.addEventListener("resize", scheduleScroll);
    scheduleScroll();
  }

  const key = new URLSearchParams(window.location.search).get("key");
  if (key && window.EventSource) {
    const parseRevision = (value) => {
      if (value === undefined || value === null || value === "") return null;
      const parsed = Number.parseInt(value, 10);
      return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : null;
    };

    let currentRevision = parseRevision(
      document.getElementById("chat-overlay-messages")?.dataset.overlayRevision
    );
    let events = null;

    const connect = (sinceRevision) => {
      if (events) {
        events.close();
      }
      const eventsUrl = new URL("/api/overlay/events", window.location.origin);
      eventsUrl.searchParams.set("key", key);
      if (sinceRevision !== null) {
        eventsUrl.searchParams.set("since", String(sinceRevision));
      }
      events = new EventSource(eventsUrl);

      events.addEventListener("chat", (event) => {
        const current = document.getElementById("chat-overlay-messages");
        if (!current) return;

        const template = document.createElement("template");
        template.innerHTML = event.data;
        const replacement = template.content.firstElementChild;
        if (replacement?.id !== "chat-overlay-messages") return;
        current.replaceWith(replacement);
        const nextRev =
          parseRevision(event.lastEventId) ??
          parseRevision(replacement.dataset.overlayRevision);
        if (nextRev !== null) {
          currentRevision = nextRev;
          replacement.dataset.overlayRevision = String(nextRev);
        }
        tickCountdowns();
        scheduleScroll();
      });

      events.addEventListener("chat_append", (event) => {
        const current = document.getElementById("chat-overlay-messages");
        if (!current) return;

        if (current.querySelector("#chat-overlay-pomodoro, #chat-overlay-poll")) {
          currentRevision = null;
          connect(null);
          return;
        }
        const nextRev = parseRevision(event.lastEventId);
        if (
          nextRev !== null &&
          currentRevision !== null &&
          nextRev !== currentRevision + 1
        ) {
          if (nextRev <= currentRevision) {
            return;
          }
          currentRevision = null;
          connect(null);
          return;
        }

        const template = document.createElement("template");
        template.innerHTML = event.data;
        const messageNode = template.content.firstElementChild;
        if (!messageNode || !messageNode.classList.contains("chat-overlay-message")) {
          return;
        }

        current
          .querySelectorAll(
            ":scope > [data-chat-overlay-empty], :scope > .hidden[aria-hidden='true']"
          )
          .forEach((el) => el.remove());
        current.appendChild(messageNode);

        if (nextRev !== null) {
          currentRevision = nextRev;
          current.dataset.overlayRevision = String(nextRev);
        }
        scheduleScroll();
      });
    };

    connect(currentRevision);

    window.addEventListener("pagehide", () => {
      if (events) events.close();
    }, { once: true });
  }

  tickCountdowns();
  window.setInterval(tickCountdowns, 1000);
})();

(() => {
  // Display options from the overlay URL: ?theme=plain|solid&size=sm|lg|xl
  // &align=top|bottom&direction=down|up|reverse&highlight=true|false plus the
  // numeric ?limit=, ?fade= and ?opacity=0..100 params. Kept in this external
  // file (rather than inline) so `<`, `>` and `&` survive HTML serving intact.
  const params = new URLSearchParams(window.location.search);
  const setChoice = (name, allowed) => {
    const value = params.get(name);
    if (allowed.includes(value)) document.body.dataset[name] = value;
  };
  setChoice("theme", ["plain", "solid"]);
  setChoice("size", ["sm", "lg", "xl"]);
  setChoice("align", ["top", "bottom"]);
  setChoice("direction", ["down", "up", "reverse"]);
  setChoice("highlight", ["true", "false"]);

  const limit = Number.parseInt(params.get("limit"), 10);
  if (Number.isInteger(limit) && limit >= 1 && limit <= 100) {
    const style = document.createElement("style");
    style.textContent = `.chat-overlay-message:nth-child(n+${limit + 1}) { display: none !important; }`;
    document.head.appendChild(style);
  }

  const fade = Number.parseInt(params.get("fade"), 10);
  if (Number.isInteger(fade) && fade > 0 && fade <= 3600) {
    const style = document.createElement("style");
    style.textContent = "@keyframes chatOverlayFade { 0%, 75% { opacity: 1; transform: translateY(0); } 100% { opacity: 0; transform: translateY(-4px); pointer-events: none; } } .chat-overlay-message { animation: chatOverlayFade " + fade + "s forwards ease-in-out; }";
    document.head.appendChild(style);
  }

  const opacity = Number.parseInt(params.get("opacity"), 10);
  if (Number.isInteger(opacity) && opacity >= 0 && opacity <= 100) {
    document.body.style.setProperty("--overlay-alpha", String(opacity / 100));
  }
})();
