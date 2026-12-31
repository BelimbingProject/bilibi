// The typed confirmation of a deletion nothing can undo (ConfirmPhrase).
;(() => {
  // Compares as `plain` in apps/base/tenancy/src/deletion_phrase.rs does.
  const plain = text => text
    .replace(/[\u2018\u2019]/g, "'")
    .replace(/[\u201c\u201d]/g, '"')
    .toLowerCase().trim().split(/\s+/).join(" ")

  // Keeps the form's submit buttons off until the typed text matches. The
  // server draws them on and checks the phrase itself, so a page without this
  // script still works. A button something else turned off (a missing 2FA
  // setup, a submit on its way) is left alone: only ours carry the mark.
  const ConfirmPhrase = {
    mounted() {
      this.form = this.el.closest("form")
      this.typed = this.input().value
      // Typing here changes nothing on the server, so a data-change form
      // does not send the text.
      this.onType = event => {
        event.stopPropagation()
        this.typed = this.input().value
        this.apply()
      }
      // A submit resets the form to what the server drew, and it never draws
      // this text. A refusal (a mistyped 2FA code) must not cost it.
      this.onReset = () => queueMicrotask(() => {
        this.input().value = this.typed
        this.apply()
      })
      this.el.addEventListener("input", this.onType)
      this.el.addEventListener("change", this.onType)
      this.form.addEventListener("reset", this.onReset)
      this.watch = new MutationObserver(() => this.apply())
      this.watch.observe(this.form, {subtree: true, childList: true, attributes: true, attributeFilter: ["disabled"]})
      this.apply()
    },
    input() {
      return this.el.querySelector("input")
    },
    apply() {
      const input = this.input()
      const matches = plain(input.value) === plain(this.el.dataset.phrase)
      // The server's refusal of an earlier text is answered.
      if (matches && input.hasAttribute("aria-invalid")) {
        input.removeAttribute("aria-invalid")
        this.el.querySelector("[id*='-error-']")?.remove()
      }
      for (const button of this.form.querySelectorAll("button[type=submit]")) {
        const ours = button.hasAttribute("data-phrase-waiting")
        if (matches && ours) {
          button.removeAttribute("data-phrase-waiting")
          button.disabled = false
        } else if (!matches && !button.disabled) {
          button.setAttribute("data-phrase-waiting", "")
          button.disabled = true
        }
      }
    },
    updated() {
      this.apply()
    },
    destroyed() {
      this.watch.disconnect()
      this.el.removeEventListener("input", this.onType)
      this.el.removeEventListener("change", this.onType)
      this.form.removeEventListener("reset", this.onReset)
    },
  }

  window.BilibiUI.registerHook("ConfirmPhrase", ConfirmPhrase)
})()
