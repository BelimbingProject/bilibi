// The one-time code inputs of templates/forms.html (FactorProof, CodeInput).
;(() => {
  // One native input is the keyboard and accessibility contract. Decorative
  // boxes follow its caret, so editing never adds eight tab stops or labels.
  // Methods own their code formats; the form still posts one credential to
  // its owner. Native FormData keeps the method choice out of event schemas.
  const FactorProof = {
    mounted() {
      this.form = this.el.closest("form")
      this.select = this.el.querySelector("select")
      this.choose = () => {
        const groups = [...this.el.querySelectorAll("[data-proof-method]")]
        const selected = this.select?.value || groups[0]?.dataset.proofMethod
        for (const group of groups) {
          group.hidden = group.dataset.proofMethod !== selected
          group.disabled = group.hidden
        }
      }
      this.qualify = event => {
        const active = this.el.querySelector("[data-proof-method]:not([disabled])")
        const name = this.el.dataset.proofName
        const code = event.formData.get(name)
        if (active && typeof code === "string" && code.trim()) {
          event.formData.set(name, `${active.dataset.proofMethod}:${code}`)
        }
      }
      this.select?.addEventListener("change", this.choose)
      this.form?.addEventListener("formdata", this.qualify)
      this.choose()
    },
    updated() { this.choose() },
    destroyed() {
      this.select?.removeEventListener("change", this.choose)
      this.form?.removeEventListener("formdata", this.qualify)
    },
  }

  const CodeInput = {
    mounted() {
      this.input = this.el.querySelector("input")
      this.boxes = [...this.el.querySelectorAll("[data-code-index]")]
      this.length = Number(this.el.dataset.codeLength)
      this.normalize = value => (this.el.hasAttribute("data-code-numeric") ?
        value.replace(/[^0-9]/g, "") : value.toUpperCase().replace(/[\s-]/g, "")).slice(0, this.length)
      // Writes only what changed: the runtime reports a child mutation inside
      // the control as an update, and rewriting an unchanged text node would
      // report another.
      this.paint = () => {
        const active = Math.min(this.input.selectionStart ?? 0, this.length - 1)
        this.boxes.forEach((box, index) => {
          const text = this.input.value[index] || ""
          if (box.textContent !== text) box.textContent = text
          box.toggleAttribute("data-active", document.activeElement === this.input &&
            (index === active || (index >= this.input.selectionStart && index < this.input.selectionEnd)))
          box.toggleAttribute("data-invalid", this.input.getAttribute("aria-invalid") === "true")
        })
      }
      this.onInput = () => {
        const caret = this.normalize(this.input.value.slice(0, this.input.selectionStart)).length
        this.input.value = this.normalize(this.input.value)
        this.input.setSelectionRange(caret, caret)
        this.paint()
      }
      this.onPaste = event => {
        const text = event.clipboardData?.getData("text")
        if (text == null) return
        event.preventDefault()
        const start = this.input.selectionStart
        const end = this.input.selectionEnd
        const code = this.normalize(text)
        // A whole code replaces the field even when pasted midway through it.
        this.input.value = code.length === this.length ? code :
          this.normalize(this.input.value.slice(0, start) + code + this.input.value.slice(end))
        const caret = code.length === this.length ? this.length : Math.min(start + code.length, this.length)
        this.input.setSelectionRange(caret, caret)
        this.input.dispatchEvent(new Event("input", {bubbles: true}))
      }
      this.onClick = event => {
        // The transparent native input remains hit-testable for touch paste.
        // Preserve ranges created by dragging, Shift-click or multi-click.
        if (event.target === this.input && (this.input.selectionStart !== this.input.selectionEnd ||
          event.shiftKey || event.detail > 1)) { this.paint(); return }
        const box = event.target === this.input ? this.boxes.find(box => {
          const rect = box.getBoundingClientRect()
          return event.clientX >= rect.left && event.clientX <= rect.right
        }) : event.target.closest("[data-code-index]")
        if (!box) return
        this.input.focus()
        const index = Math.min(Number(box.dataset.codeIndex), this.input.value.length)
        this.input.setSelectionRange(index, index)
        this.paint()
      }
      this.input.value = this.normalize(this.input.value)
      this.input.classList.add("absolute", "inset-0", "w-full", "opacity-0")
      this.el.querySelector("[data-code-boxes]").hidden = false
      this.input.addEventListener("input", this.onInput)
      this.input.addEventListener("paste", this.onPaste)
      for (const event of ["focus", "blur", "keyup", "select"]) this.input.addEventListener(event, this.paint)
      this.el.addEventListener("click", this.onClick)
      this.paint()
    },
    updated() {
      this.input.classList.add("absolute", "inset-0", "w-full", "opacity-0")
      this.el.querySelector("[data-code-boxes]").hidden = false
      this.input.value = this.normalize(this.input.value)
      this.paint()
    },
    destroyed() {
      this.input.removeEventListener("input", this.onInput)
      this.input.removeEventListener("paste", this.onPaste)
      for (const event of ["focus", "blur", "keyup", "select"]) this.input.removeEventListener(event, this.paint)
      this.el.removeEventListener("click", this.onClick)
    },
  }

  for (const [name, hook] of Object.entries({FactorProof, CodeInput})) {
    window.BilibiUI.registerHook(name, hook)
  }
})()
