// Browser behaviour for the shared form controls in templates/forms.html.
// This file holds the StepUpGate cover and the inline form and picker; the
// other controls are one file each beside it (code_input.js, colour_input.js,
// combobox.js, secrets.js, disclosure.js, widgets.js, step_up_code.js,
// clipboard.js, date_input.js, filter_sheet.js, switch_input.js, chat.js,
// chart_fit.js), all served together as /assets/hooks.js (src/assets.rs).
// Each registers with the shared `data-hook` runtime in ui.js
// (BilibiUI.registerHook), which mounts a control when it enters the
// document, calls updated when its subtree is patched and destroyed when it
// leaves. The server owns every value and the option vocabulary; a hook owns
// only transient state (open, query, caret, masked-or-shown). A hook reports
// intent with `this.emit(event, values)`, the runtime's bubbling
// `bilibi:event` CustomEvent, and hears a server push as a `window` event
// `bilibi:<name>` with the payload in detail. ui.js must load first.
(() => {
  window.BilibiUI.registerHook("StepUpGate", {
    mounted() {
      this.card = this.el.querySelector("#step-up-card")
      this.controls = () => [...this.card.querySelectorAll(
        'a[href], button, input:not([type="hidden"]), select, textarea, [tabindex]'
      )].filter(control => control.tabIndex >= 0 && !control.matches(":disabled") && control.getClientRects().length)
      this.focusCode = () => {
        if (!this.el.isConnected) return
        const controls = this.controls()
        const target = controls.find(control => control.matches("input")) || controls[0] || this.card
        target.focus()
      }
      this.keydown = async event => {
        if (event.key === "Escape") {
          event.preventDefault()
          if (this.leaving) return
          this.leaving = true
          const navigation = window.navigation
          const current = navigation?.currentEntry
          const previous = navigation?.entries().find(entry => entry.index === current?.index - 1)
          const here = location.origin + location.pathname + location.search
          if (previous?.url && new URL(previous.url).origin === location.origin && previous.url.split("#")[0] !== here) {
            const response = await fetch(previous.url, {method: "HEAD", cache: "no-store"}).catch(() => null)
            if (!this.el.isConnected || navigation.currentEntry !== current) {
              this.leaving = false
              return
            }
            if (response?.ok && !response.headers.has("x-bilibi-step-up")) {
              history.back()
              return
            }
          }
          location.assign(this.el.closest('[data-live-socket="/portal/live"]') ? "/portal" : "/")
          return
        }
        if (event.key !== "Tab") return
        const controls = this.controls()
        const active = controls.indexOf(document.activeElement)
        if (active < 0 || (event.shiftKey ? active === 0 : active === controls.length - 1)) {
          event.preventDefault()
          const target = (event.shiftKey ? controls.at(-1) : controls[0]) || this.card
          target.focus()
        }
      }
      this.focusin = event => {
        if (!this.card.contains(event.target)) this.focusCode()
      }
      document.addEventListener("keydown", this.keydown, true)
      document.addEventListener("focusin", this.focusin)
      this.focusCode()
    },
    updated() {
      this.card = this.el.querySelector("#step-up-card")
      if (!this.card.contains(document.activeElement)) this.focusCode()
    },
    destroyed() {
      document.removeEventListener("keydown", this.keydown, true)
      document.removeEventListener("focusin", this.focusin)
    },
  })

  // The server owns opening/closing; this hook owns keyboard and focus only.
  window.BilibiUI.registerHook("InlineForm", {
    mounted() {
      this.keydown = event => {
        if (this.el.dataset.editing !== "true" || event.defaultPrevented) return
        if (event.key === "Escape") {
          event.preventDefault()
          event.stopPropagation()
          this.emit(this.el.dataset.cancelEvent, {key: this.el.dataset.key})
        } else if (event.key === "Enter" && !event.isComposing &&
                   event.target.matches("input:not([type=button]):not([type=submit])")) {
          event.preventDefault()
          this.el.querySelector("form")?.requestSubmit()
        }
      }
      this.el.addEventListener("keydown", this.keydown)
      this.updated()
    },
    updated() {
      const editing = this.el.dataset.editing === "true"
      if (editing !== this.editing) {
        this.editing = editing
        const target = editing ? this.el.querySelector("input:not([type=hidden]):not([hidden]):not([disabled]), select, textarea") : this.el.querySelector("button")
        if (editing || this.wasEditing) target?.focus()
        this.wasEditing = editing
      }
    },
    destroyed() { this.el.removeEventListener("keydown", this.keydown) },
  })

  // Read-first fact backed by a server-searched combobox: the server owns
  // opening, search hits and closing; this hook owns focus, Escape and
  // outside dismissal so it behaves like InlineChoice.
  window.BilibiUI.registerHook("InlinePicker", {
    mounted() {
      this.editing = this.el.dataset.editing === "true"
      this.wasEditing = this.editing
      this.returnFocus = false
      this.closing = false
      this.committed = false
      this.searchForm = this.el.querySelector('form[data-change]')
      this.cancelSearch = () => document.dispatchEvent(new CustomEvent("bilibi:cancel-change", {detail: this.searchForm}))
      this.cancel = returnFocus => {
        if (this.el.dataset.editing !== "true" || this.closing || this.committed) return
        this.closing = true
        this.cancelSearch()
        this.returnFocus = returnFocus
        const payload = this.el.dataset.key ? {key: this.el.dataset.key} : {}
        this.emit(this.el.dataset.cancelEvent, {...payload, passive: true})
      }
      this.onKeyDown = event => {
        if (event.isComposing) return
        if (this.el.dataset.editing !== "true") {
          if (event.key === "F2" && event.target.closest('[data-role="trigger"]')) {
            event.preventDefault()
            const payload = this.el.dataset.key ? {key: this.el.dataset.key} : {}
            this.emit(this.el.dataset.openEvent, payload)
          }
          return
        }
        if (event.key === "Escape") {
          event.preventDefault()
          event.stopPropagation()
          this.cancel(true)
        }
      }
      this.onEvent = event => {
        if (event.target === this.el) return
        if (this.el.dataset.editing === "true" && event.detail?.event !== this.el.dataset.cancelEvent) {
          this.cancelSearch()
          this.committed = true
          this.returnFocus = true
        }
      }
      this.onFocusOut = event => {
        if (this.el.dataset.editing !== "true") return
        if (event.relatedTarget && this.el.contains(event.relatedTarget)) return
        requestAnimationFrame(() => {
          if (this.el.dataset.editing === "true" && !this.el.contains(document.activeElement)) {
            this.cancel(false)
          }
        })
      }
      this.onPointerDown = event => {
        if (this.el.dataset.editing === "true" && !this.el.contains(event.target)) {
          this.cancel(false)
        }
      }
      this.el.addEventListener("keydown", this.onKeyDown, true)
      this.el.addEventListener("bilibi:event", this.onEvent)
      this.el.addEventListener("focusout", this.onFocusOut)
      document.addEventListener("pointerdown", this.onPointerDown)
      if (this.editing) this.focusInput()
    },
    focusInput() {
      queueMicrotask(() => {
        if (this.el.dataset.editing !== "true") return
        const input = this.el.querySelector('[role="combobox"]')
        if (input && document.activeElement !== input) input.focus()
      })
    },
    updated() {
      const editing = this.el.dataset.editing === "true"
      if (editing !== this.editing) {
        this.editing = editing
        if (editing) {
          this.searchForm = this.el.querySelector('form[data-change]')
          this.closing = false
          this.committed = false
          this.returnFocus = false
          this.focusInput()
        } else {
          this.cancelSearch()
          const shouldFocus = this.wasEditing && (this.returnFocus || this.committed)
          this.closing = false
          this.committed = false
          this.returnFocus = false
          if (shouldFocus) this.el.querySelector('[data-role="trigger"]')?.focus()
        }
        this.wasEditing = editing
      }
    },
    destroyed() {
      this.el.removeEventListener("keydown", this.onKeyDown, true)
      this.el.removeEventListener("bilibi:event", this.onEvent)
      this.el.removeEventListener("focusout", this.onFocusOut)
      document.removeEventListener("pointerdown", this.onPointerDown)
    },
  })
})()
