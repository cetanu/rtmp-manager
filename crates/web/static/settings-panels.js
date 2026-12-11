class SettingsPanels extends HTMLElement {
  #handlingInvalid = false;

  constructor() {
    super();
    this.addEventListener("click", (event) => {
      const tab = event.target.closest('[role="tab"]');
      if (tab) this.#select(tab);
    });
    this.addEventListener("keydown", (event) => {
      const tab = event.target.closest('[role="tab"]');
      if (!tab) return;

      const tabs = [...this.querySelectorAll('[role="tab"]')];
      const index = tabs.indexOf(tab);
      let next;
      switch (event.key) {
        case "ArrowLeft": next = (index + tabs.length - 1) % tabs.length; break;
        case "ArrowRight": next = (index + 1) % tabs.length; break;
        case "Home": next = 0; break;
        case "End": next = tabs.length - 1; break;
        default: return;
      }

      event.preventDefault();
      this.#select(tabs[next]);
      tabs[next].focus();
    });
    this.addEventListener("invalid", (event) => {
      if (this.#handlingInvalid) return;
      const panel = event.target.closest('[role="tabpanel"]');
      if (!panel) return;

      // Reveal the first invalid field before the browser tries to focus it.
      this.#handlingInvalid = true;
      this.#select(document.getElementById(panel.getAttribute("aria-labelledby")));
      queueMicrotask(() => { this.#handlingInvalid = false; });
    }, true);
  }

  #select(selected) {
    for (const tab of this.querySelectorAll('[role="tab"]')) {
      const active = tab === selected;
      tab.setAttribute("aria-selected", String(active));
      tab.tabIndex = active ? 0 : -1;
      document.getElementById(tab.getAttribute("aria-controls")).hidden = !active;
    }
  }
}

customElements.define("rtmp-settings-panels", SettingsPanels);

// Progressive enhancement: submit #configForm via fetch to avoid full-page reloads.
document.addEventListener("submit", async (event) => {
  const form = event.target;
  if (!(form instanceof HTMLFormElement) || form.id !== "configForm") return;

  const submitter = event.submitter;
  event.preventDefault();

  const originalText = submitter instanceof HTMLButtonElement ? submitter.textContent : null;
  if (submitter instanceof HTMLButtonElement) {
    submitter.disabled = true;
    submitter.textContent = "Saving...";
  }

  try {
    const formData = submitter ? new FormData(form, submitter) : new FormData(form);
    const body = new URLSearchParams();
    for (const [key, value] of formData.entries()) {
      if (typeof value === "string") body.append(key, value);
    }

    const action = submitter?.getAttribute("formaction") || form.getAttribute("action") || "/api/config";
    const response = await fetch(action, {
      method: "POST",
      headers: {
        "Content-Type": "application/x-www-form-urlencoded",
        "X-Requested-With": "fetch",
      },
      body: body.toString(),
    });

    if (!response.ok) {
      const text = (await response.text()).trim();
      const message = text || `Failed to save configuration (HTTP ${response.status})`;
      if (typeof window.showError === "function") {
        window.showError(message);
      }
      return;
    }

    // Clear password fields so freshly saved secrets aren't left in DOM inputs.
    for (const input of form.querySelectorAll('input[type="password"]')) {
      input.value = "";
    }

    if (submitter instanceof HTMLButtonElement && originalText !== null) {
      submitter.textContent = "Saved";
      setTimeout(() => {
        if (submitter.isConnected) {
          submitter.textContent = originalText;
        }
      }, 1500);
    }
  } catch (err) {
    if (typeof window.showError === "function") {
      window.showError(err?.message || "Network error while saving configuration");
    }
  } finally {
    if (submitter instanceof HTMLButtonElement) {
      submitter.disabled = false;
      if (submitter.textContent === "Saving..." && originalText !== null) {
        submitter.textContent = originalText;
      }
    }
  }
});
