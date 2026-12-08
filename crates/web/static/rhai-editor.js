class RhaiScriptEditor extends HTMLElement {
  #editor;

  async connectedCallback() {
    try {
      const { mountEditor } = await import(this.dataset.editorSrc);
      if (this.isConnected && !this.#editor) this.#editor = mountEditor(this);
    } catch (error) {
      console.error("Could not load the Rhai editor", error);
    }
  }

  disconnectedCallback() {
    queueMicrotask(() => {
      if (this.isConnected || !this.#editor) return;
      this.#editor.destroy();
      this.#editor = undefined;
    });
  }

  get selection() {
    return this.#editor?.selection;
  }

  get inputTarget() {
    return this.#editor?.inputTarget;
  }

  replaceSelection(text) {
    if (!this.#editor) return false;
    this.#editor.replaceSelection(text);
    return true;
  }
}

customElements.define("rhai-script-editor", RhaiScriptEditor);
