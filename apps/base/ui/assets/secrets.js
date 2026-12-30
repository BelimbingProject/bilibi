// The password and stored-secret controls of templates/forms.html
// (SecretReveal, SecretClear, SecretStored).
;(() => {
  // Companion to the reveal option of a password input.
  //
  // The input's `type` is the only record of masked-or-shown: the click flips
  // it, and everything else is derived from it -- the button's accessible
  // name, its title and which glyph shows -- by one read of the attribute, so
  // however many clicks land the state cannot drift, and a stored secret
  // that sets `type` itself (SecretStored) is reflected the same way.
  //
  // A pointer press on the toggle must not pull focus out of the input, and
  // the caret must survive the type swap (browsers reset the selection when
  // `type` changes), so the user can look, then keep typing where they were.
  // Keyboard activation still focuses the button as usual.
  const SecretReveal = {
    mounted() {
      this.input = document.getElementById(this.el.getAttribute("aria-controls"))
      this.showGlyph = document.getElementById(`${this.el.id}-show`)
      this.hideGlyph = document.getElementById(`${this.el.id}-hide`)

      this.sync = () => {
        const shown = this.input.getAttribute("type") === "text"
        const labels = this.el.dataset

        this.el.setAttribute("aria-label", shown ? labels.hideLabel : labels.showLabel)
        this.el.setAttribute("title", shown ? labels.hideTitle : labels.showTitle)
        this.showGlyph.classList.toggle("hidden", shown)
        this.hideGlyph.classList.toggle("hidden", !shown)
      }

      this.onMouseDown = event => event.preventDefault()

      this.onClick = () => {
        const focused = document.activeElement === this.input
        const {selectionStart, selectionEnd} = this.input
        this.input.setAttribute("type", this.input.getAttribute("type") === "text" ? "password" : "text")
        if (focused) this.input.setSelectionRange(selectionStart, selectionEnd)
      }

      // A shown secret goes back to a password box as its form submits, so
      // the browser offers to save it as a password and never keeps it in
      // its text-field history.
      this.form = this.input.form
      this.onSubmit = () => this.input.setAttribute("type", "password")

      this.el.addEventListener("mousedown", this.onMouseDown)
      this.el.addEventListener("click", this.onClick)
      this.form?.addEventListener("submit", this.onSubmit, true)

      this.masking = new MutationObserver(this.sync)
      this.masking.observe(this.input, {attributeFilter: ["type"]})

      this.sync()
    },

    updated() {
      this.sync()
    },

    destroyed() {
      this.masking.disconnect()
      this.form?.removeEventListener("submit", this.onSubmit, true)
      this.el.removeEventListener("mousedown", this.onMouseDown)
      this.el.removeEventListener("click", this.onClick)
    },
  }

  // Clear a stored secret's keep-current mask in the input property that
  // forms submit. Changing the value attribute would leave the submitted
  // value intact.
  const SecretClear = {
    mounted() {
      this.input = document.getElementById(this.el.dataset.inputId)
      this.clear = () => {
        this.input.value = ""
        this.input.dispatchEvent(new Event("secret:cleared"))
        this.input.focus()
      }
      this.el.addEventListener("click", this.clear)
    },

    destroyed() {
      this.el.removeEventListener("click", this.clear)
    },
  }

  // Only a successful server-side reauthentication sends plaintext to this
  // hook, as a `bilibi:secret:reveal` window event ({id, value, duration_ms})
  // dispatched by the transport. No plaintext
  // is rendered in initial HTML or kept in a hook field. The input property
  // is reset locally even if the connection drops before the timeout. A value
  // the user types or clears during the window is kept, never re-masked.
  const SecretStored = {
    mounted() {
      this.mask = this.el.value
      this.stop = () => {
        clearTimeout(this.timer)
        this.revealing = false
        this.el.type = "password"
      }
      this.onReveal = ({detail}) => {
        const {id, value, duration_ms} = detail || {}
        if (id !== this.el.id) return
        clearTimeout(this.timer)
        this.el.value = value
        this.el.type = "text"
        this.revealing = true
        this.timer = setTimeout(() => this.hide(), duration_ms)
      }
      this.el.addEventListener("secret:cleared", this.stop)
      this.el.addEventListener("input", this.stop)
      window.addEventListener("bilibi:secret:reveal", this.onReveal)
    },

    hide() {
      if (this.revealing) this.el.value = this.mask
      this.stop()
    },

    destroyed() {
      this.hide()
      this.el.removeEventListener("secret:cleared", this.stop)
      this.el.removeEventListener("input", this.stop)
      window.removeEventListener("bilibi:secret:reveal", this.onReveal)
    },
  }

  for (const [name, hook] of Object.entries({SecretReveal, SecretClear, SecretStored})) {
    window.BilibiUI.registerHook(name, hook)
  }
})()
