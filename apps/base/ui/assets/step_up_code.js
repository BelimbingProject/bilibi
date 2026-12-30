// The six digit boxes of an inline step-up (StepUpCode).
;(() => {
  // Six digit boxes for an inline step-up. The named fallback is the posted
  // value and stays usable when JavaScript does not run. Typing does not
  // bubble, so a data-change form does not replace the boxes mid-entry.
  const StepUpCode = {
    mounted() {
      this.fallback = this.el.querySelector("[data-step-up-value]")
      this.boxesWrap = this.el.querySelector("[data-step-up-boxes]")
      this.boxes = [...this.el.querySelectorAll("[data-digit]")]
      this.sawInvalid = false
      this.editing = false
      this.form = this.el.closest("form")
      this.onSubmit = () => {
        this.editing = false
        this.sawInvalid = false
      }
      this.onInput = event => {
        const box = event.target
        if (!box.dataset || box.dataset.digit == null) return
        const index = Number(box.dataset.digit)
        const digits = box.value.replace(/\D/g, "")
        // A filled box keeps the new digit. A longer insert is a paste or autofill.
        if (event.inputType === "insertText" && /^\d$/.test(event.data || "") && digits.length > 1) {
          box.value = event.data
          this.sync()
          this.dismissError()
          this.focus(index + 1)
          return
        }
        if (digits.length > 1) {
          this.fill(index, digits)
          this.dismissError()
          return
        }
        box.value = digits
        this.sync()
        this.dismissError()
        if (digits) this.focus(index + 1)
      }
      this.onKey = event => {
        const box = event.target
        if (!box.dataset || box.dataset.digit == null) return
        const index = Number(box.dataset.digit)
        if (event.key === "ArrowLeft") {
          event.preventDefault()
          this.focus(index - 1)
        } else if (event.key === "ArrowRight") {
          event.preventDefault()
          this.focus(index + 1)
        } else if (event.key === "Backspace") {
          if (box.value) {
            box.value = ""
            this.sync()
            this.dismissError()
          } else if (index > 0) {
            event.preventDefault()
            this.boxes[index - 1].value = ""
            this.focus(index - 1)
            this.sync()
            this.dismissError()
          }
        }
      }
      this.onPaste = event => {
        const box = event.target
        if (!box.dataset || box.dataset.digit == null) return
        const text = event.clipboardData?.getData("text")
        if (text == null) return
        event.preventDefault()
        this.fill(Number(box.dataset.digit), text)
        this.dismissError()
      }
      this.block = event => {
        if (event.target.closest && event.target.closest("[data-step-up-boxes], [data-step-up-value]")) {
          event.stopPropagation()
        }
      }
      this.el.addEventListener("input", this.block)
      this.el.addEventListener("change", this.block)
      this.form?.addEventListener("submit", this.onSubmit)
      for (const box of this.boxes) {
        box.addEventListener("input", this.onInput)
        box.addEventListener("keydown", this.onKey)
        box.addEventListener("paste", this.onPaste)
      }
      this.enhance()
      if (this.fallback.value) this.fill(0, this.fallback.value)
      this.applyInvalid(true)
    },
    enhance() {
      if (!this.fallback || this.fallback.hidden) return
      this.fallback.hidden = true
      this.fallback.tabIndex = -1
      this.fallback.setAttribute("aria-hidden", "true")
      if (this.boxesWrap) this.boxesWrap.hidden = false
    },
    fill(start, raw) {
      const digits = String(raw).replace(/\D/g, "").slice(0, 6)
      if (!digits) return
      if (digits.length >= 6) {
        this.boxes.forEach((box, index) => { box.value = digits[index] || "" })
      } else {
        for (let i = 0; i < digits.length && start + i < this.boxes.length; i++) {
          this.boxes[start + i].value = digits[i]
        }
      }
      this.sync()
      this.focus(Math.min((digits.length >= 6 ? 0 : start) + digits.length, this.boxes.length - 1))
    },
    sync() {
      this.fallback.value = this.boxes.map(box => box.value).join("")
    },
    focus(index) {
      const box = this.boxes[index]
      if (box) box.focus()
    },
    clear() {
      for (const box of this.boxes) box.value = ""
      this.fallback.value = ""
    },
    // The red boxes and the line are for the refused code. The next edit drops them.
    dismissError() {
      this.editing = true
      for (const box of this.boxes) box.removeAttribute("data-invalid")
      const group = this.el.querySelector("[role='group']")
      if (group) {
        group.removeAttribute("aria-invalid")
        group.removeAttribute("aria-describedby")
      }
      if (this.fallback) this.fallback.removeAttribute("aria-invalid")
      const error = this.el.querySelector("[id$='-error']")
      if (error) error.hidden = true
    },
    applyInvalid(fromMount) {
      const invalid = this.el.hasAttribute("data-invalid")
      if (!invalid) {
        this.sawInvalid = false
        this.editing = false
        for (const box of this.boxes) box.removeAttribute("data-invalid")
        return
      }
      if (this.editing) {
        this.dismissError()
        return
      }
      for (const box of this.boxes) box.setAttribute("data-invalid", "")
      if (!this.sawInvalid) {
        this.sawInvalid = true
        this.clear()
        const first = this.boxes[0]
        if (first && (fromMount || document.activeElement !== first)) first.focus()
      }
    },
    updated() {
      this.enhance()
      this.applyInvalid(false)
    },
    destroyed() {
      this.el.removeEventListener("input", this.block)
      this.el.removeEventListener("change", this.block)
      this.form?.removeEventListener("submit", this.onSubmit)
      for (const box of this.boxes) {
        box.removeEventListener("input", this.onInput)
        box.removeEventListener("keydown", this.onKey)
        box.removeEventListener("paste", this.onPaste)
      }
    },
  }

  window.BilibiUI.registerHook("StepUpCode", StepUpCode)
})()
