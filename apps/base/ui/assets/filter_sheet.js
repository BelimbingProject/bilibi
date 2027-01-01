// The filter toolbar's phone sheet (FilterSheet).
;(() => {
  // FilterSheet (the filter toolbar of templates/lists.html): below `sm` the
  // filters other than search sit in a <dialog> sheet. This hook only opens
  // and closes it and resets a filter whose chip is removed; the filters
  // themselves stay ordinary form controls, so a change posts with the form
  // and the server's reply re-renders the count and the chips. The patcher
  // keeps the dialog's `open`, so the sheet stays up while filters apply.
  const WIDE = window.matchMedia("(min-width: 40rem)")

  // A removed chip puts its filter back to the first choice (a select's
  // "All"), unticks a multi-select and empties a date, then raises one
  // change, which live.js turns into the toolbar's event.
  const reset = (control) => {
    let changed = null
    // A combobox returns to its unset choice through its hidden value.
    const held = control.querySelector("input[data-unset]")
    if (held) {
      if (held.value !== held.dataset.unset) {
        held.value = held.dataset.unset
        held.dispatchEvent(new Event("change", {bubbles: true}))
      }
      return
    }
    for (const el of control.querySelectorAll("select, input")) {
      if (el.disabled) continue
      if (el.tagName === "SELECT") {
        const first = el.options[0]?.value ?? ""
        if (el.value !== first) { el.value = first; changed = el }
      } else if (el.type === "checkbox" || el.type === "radio") {
        if (el.checked) { el.checked = false; changed = el }
      } else if (el.type !== "hidden" || el.name) {
        if (el.value !== "") { el.value = ""; changed = el }
      }
    }
    changed?.dispatchEvent(new Event("change", {bubbles: true}))
  }

  window.BilibiUI.registerHook("FilterSheet", {
    mounted() {
      const id = this.el.id
      this.sheet = () => this.el.querySelector(`#${CSS.escape(id)}-filters`)
      this.onClick = (event) => {
        const sheet = this.sheet()
        if (!sheet) return
        const button = event.target instanceof Element ? event.target.closest("button") : null
        if (event.target === sheet && sheet.open) {
          // A click on the backdrop lands on the dialog itself.
          const box = sheet.getBoundingClientRect()
          const inside = event.clientX >= box.left && event.clientX <= box.right && event.clientY >= box.top && event.clientY <= box.bottom
          if (!inside) sheet.close()
          return
        }
        if (!button) return
        if (button.id === `${id}-filters-open`) {
          if (!WIDE.matches && !sheet.open) {
            sheet.showModal()
            // A pointer or touch tap opens the sheet without leaving a focus ring on Close.
            // showModal() already focused Close, so blur it before setting the ring state.
            const fromPointer = Boolean(event.pointerType) || (event.detail ?? 0) > 0 || window.matchMedia("(pointer: coarse)").matches
            const close = sheet.querySelector(`#${CSS.escape(id)}-filters-close`)
            if (close) {
              close.blur()
              close.focus({focusVisible: !fromPointer})
            }
          }
        } else if (button.id === `${id}-filters-close` || button.id === `${id}-filters-done`) {
          sheet.close()
        } else if (button.id.startsWith(`${id}-chip-`) && button.id.endsWith("-remove")) {
          const control = this.el.querySelector(`[data-filter-control="${CSS.escape(button.value)}"]`)
          if (control) reset(control)
        }
      }
      // Widening past `sm` draws the filters in the row again, so a sheet
      // left open would hold the top layer with nothing to show.
      this.onWide = () => {
        const sheet = this.sheet()
        if (WIDE.matches && sheet?.open) sheet.close()
      }
      this.el.addEventListener("click", this.onClick)
      WIDE.addEventListener("change", this.onWide)
    },
    destroyed() {
      this.el.removeEventListener("click", this.onClick)
      WIDE.removeEventListener("change", this.onWide)
    },
  })
})()
