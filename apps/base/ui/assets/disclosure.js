// Disclosures that close on a press outside (DisclosureDismiss) and the
// multi-select built on it (MultiSelect).
;(() => {
  // Companion to the multi-select and the record history disclosure. The
  // first `[aria-expanded]` inside the wrapper is the trigger whose state is
  // the single record of open; the list and the chevron derive from it in
  // CSS, so they cannot disagree with it. This hook writes that one attribute
  // on every path: the trigger's click toggles it, and a click outside the
  // field, focus leaving the field, and Escape close it.
  //
  // Escape listens on `window`, not the field: Safari and macOS Firefox blur
  // without focusing the button being pressed, so a list opened by mouse
  // there is open while focus sits on `body`, and a listener on the field
  // would never see the key. It is attached only while the list is open, so
  // no closed field is watching keys and no other Escape handler on the page
  // loses one. Reaching that far means the key also arrives from a search
  // box the user is typing in, so only a press with focus already inside the
  // field returns focus to the trigger; everywhere else the list closes and
  // the caret stays where the user put it.
  //
  // A pointer press starting inside the field is not focus leaving it, even
  // when the browser reports no new target: the click that press belongs to
  // already owns the toggle, so dismissing on the blur would close the list
  // and let the same click reopen it. The press ends on the release, which
  // arrives even when the click never does.
  //
  // A wrapper marked `data-keep-on-blur` is a bar a person works in rather
  // than a list they pick from: it closes on its own control and on Escape,
  // and on a click outside it only if it also carries `data-click-away`.
  //
  // A press outside moves focus before its click, on touch only after the
  // finger has lifted. A list in the page flow that closed on that blur would
  // move what is under the finger and the click would miss, so while `pressed`
  // the blur is ignored and `away` runs after the click. A scroll
  // (pointercancel) leaves the list open; a key ends the press.
  const outsideWatch = (root, away) => {
    const watch = {pressed: false}
    const down = e => (watch.pressed = !root.contains(e.target))
    const end = () => (watch.pressed = false)
    const click = e => {
      end()
      if (!root.contains(e.target)) setTimeout(away)
    }
    const listeners = [["pointerdown", down], ["pointercancel", end], ["keydown", end], ["click", click]]
    watch.start = () => listeners.forEach(([name, listen]) => document.addEventListener(name, listen, true))
    watch.stop = () => {
      end()
      listeners.forEach(([name, listen]) => document.removeEventListener(name, listen, true))
    }
    return watch
  }

  const DisclosureDismiss = {
    mounted() {
      this.pressing = false
      this.listening = false
      this.trigger = this.el.querySelector("[aria-expanded]")
      this.keepOnBlur = this.el.hasAttribute("data-keep-on-blur")
      this.clickAway = !this.keepOnBlur || this.el.hasAttribute("data-click-away")

      this.isOpen = () => this.trigger.getAttribute("aria-expanded") === "true"
      this.dismiss = () => this.trigger.setAttribute("aria-expanded", "false")
      this.escape = () => {
        this.dismiss()
        this.trigger.focus()
      }
      this.toggle = () => this.trigger.setAttribute("aria-expanded", this.isOpen() ? "false" : "true")
      this.onClose = e => {
        if (e.target.closest('[data-role="disclosure-close"]')) this.escape()
      }

      this.onPointerDown = () => (this.pressing = true)
      this.onPressEnd = () => (this.pressing = false)

      // Escape closes only this open list: a dialog or inline editor around
      // it keeps its draft and closes on the next Escape.
      this.onKeyDown = e => {
        if (e.key !== "Escape") return

        // A modal dialog in the top layer owns Escape before any disclosure behind it.
        if (document.querySelector("dialog:modal") && !this.el.closest("dialog:modal")) return

        // A list or menu open inside this one closes first.
        if (this.el.querySelector('[role="combobox"][aria-expanded="true"], :scope [data-hook="DisclosureDismiss"] > [aria-expanded="true"]')) return

        if (this.el.contains(document.activeElement)) {
          e.preventDefault()
          e.stopPropagation()
          window.addEventListener("keyup", this.onEscapeUp, true)
          this.escape()
        } else this.dismiss()
      }

      this.onEscapeUp = e => {
        if (e.key !== "Escape") return
        e.preventDefault()
        e.stopPropagation()
        window.removeEventListener("keyup", this.onEscapeUp, true)
      }

      this.outside = outsideWatch(this.el, () => this.dismiss())

      this.onFocusOut = e => {
        if (this.keepOnBlur) return

        if (this.pressing) {
          this.pressing = false
          return
        }

        if (this.outside.pressed) return

        if (e.relatedTarget && this.el.contains(e.relatedTarget)) return

        this.dismiss()
      }

      this.syncListeners = () => {
        const open = this.isOpen()
        if (open === this.listening) return

        this.listening = open

        if (open) {
          window.addEventListener("keydown", this.onKeyDown, true)
          if (this.clickAway) this.outside.start()
        } else {
          window.removeEventListener("keydown", this.onKeyDown, true)
          this.outside.stop()
        }
      }

      this.expansion = new MutationObserver(this.syncListeners)
      this.expansion.observe(this.trigger, {attributeFilter: ["aria-expanded"]})

      this.trigger.addEventListener("click", this.toggle)
      this.el.addEventListener("click", this.onClose)
      this.el.addEventListener("pointerdown", this.onPointerDown)
      this.el.addEventListener("focusout", this.onFocusOut)
      window.addEventListener("pointerup", this.onPressEnd)
      window.addEventListener("pointercancel", this.onPressEnd)

      this.syncListeners()
    },

    destroyed() {
      this.expansion.disconnect()
      this.el.removeEventListener("click", this.onClose)
      window.removeEventListener("keyup", this.onEscapeUp, true)
      this.trigger.removeEventListener("click", this.toggle)
      this.el.removeEventListener("pointerdown", this.onPointerDown)
      this.el.removeEventListener("focusout", this.onFocusOut)
      window.removeEventListener("keydown", this.onKeyDown, true)
      this.outside.stop()
      window.removeEventListener("pointerup", this.onPressEnd)
      window.removeEventListener("pointercancel", this.onPressEnd)
    },
  }

  // multi_select disclosure with Bilibi's inset chip presentation.
  // Supports both local option lists (auto-filtered when >7 options) and
  // server-backed search (data-server-search). Values remain the owner's;
  // overflow is measured from the actual field width.
  const MultiSelect = {
    mounted() {
      if (this.el.hasAttribute("data-server-search")) {
        this.mountServerSearch()
      } else {
        this.mountLocal()
      }
    },
    mountLocal() {
      this.serverSearch = false
      DisclosureDismiss.mounted.call(this)
      this.paintChips = () => {
        const row = this.el.querySelector("[data-chip-row]")
        if (!row || !row.clientWidth) return
        const chips = [...row.querySelectorAll("[data-selected-chip]")].filter(chip => !chip.hidden)
        const marker = row.querySelector("[data-chip-overflow]")
        const gap = parseFloat(getComputedStyle(row).columnGap) || 0
        const widths = chips.map(chip => chip.getBoundingClientRect().width)
        const total = widths.reduce((sum, width) => sum + width, 0) + Math.max(0, chips.length - 1) * gap
        let visible = chips.length
        if (!this.el.hasAttribute("data-wrap-chips") && total > row.clientWidth) {
          const budget = row.clientWidth - parseFloat(getComputedStyle(marker).width) - gap
          let used = 0
          visible = 0
          for (const width of widths) {
            const next = used + (visible ? gap : 0) + width
            if (next > budget) break
            used = next
            visible++
          }
        }
        chips.forEach((chip, index) => {
          const hidden = index >= visible
          if (chip.hasAttribute("data-overflow") !== hidden) chip.toggleAttribute("data-overflow", hidden)
          if (chip.getAttribute("aria-hidden") !== String(hidden)) chip.setAttribute("aria-hidden", String(hidden))
        })
        const hidden = visible === chips.length
        if (marker.hidden !== hidden) marker.hidden = hidden
        const title = hidden ? "" : `${chips.length - visible} more selected`
        if (marker.title !== title) marker.title = title
      }
      this.scheduleChips = () => {
        if (this.chipFrame) return
        this.chipFrame = requestAnimationFrame(() => {
          this.chipFrame = null
          this.paintChips()
        })
      }
      this.removeChip = event => {
        const button = event.target.closest(".ui-multi-remove")
        if (!button || button.disabled) return
        if (!button.hasAttribute("data-remove-value")) {
          this.trigger.focus()
          return
        }
        const input = [...this.el.querySelectorAll('input[type="checkbox"]')]
          .find(option => option.value === button.dataset.removeValue)
        if (!input || input.disabled) return
        input.checked = false
        input.dispatchEvent(new Event("change", {bubbles: true}))
        this.trigger.focus()
      }
      // A tick shows or hides its server-rendered chip and the count at once,
      // also where no server render follows (an inline editor, a plain form).
      this.followTick = event => {
        const box = event.target
        if (!(box instanceof HTMLInputElement) || box.type !== "checkbox") return
        const chip = [...this.el.querySelectorAll("[data-selected-chip]")].find(item => item.dataset.selectedChip === box.value)
        if (chip && chip.hidden === box.checked) chip.hidden = !box.checked
        const selected = [...this.el.querySelectorAll('input[type="checkbox"]')].filter(item => item.checked)
        const ticked = selected.length
        const summary = this.el.querySelector("[data-filter-summary]")
        if (summary) {
          const templates = this.el.dataset.selectionLabel.split("|")
          summary.textContent = ticked === 0 ? this.el.dataset.placeholder : ticked === 1
            ? selected[0].nextElementSibling.textContent
            : (templates[1] || templates[0]).replace(":count", ticked)
        }
        const count = this.el.querySelector("[data-selected-count]")
        const counted = ticked ? `(${ticked} selected)` : ""
        if (count && count.textContent !== counted) count.textContent = counted
        const placeholder = this.el.querySelector("[data-chip-placeholder]")
        if (placeholder && placeholder.hidden !== ticked > 0) placeholder.hidden = ticked > 0
        this.scheduleChips()
      }
      this.applyFilter = () => {
        const search = this.el.querySelector("[data-multi-search]")
        if (!search) return
        const query = search.value.trim().toLocaleLowerCase()
        const options = [...this.el.querySelectorAll("[data-multi-option]")]
        let visible = 0
        for (const option of options) {
          const hide = query.length > 0 && !option.textContent.toLocaleLowerCase().includes(query)
          if (option.hidden !== hide) option.hidden = hide
          if (!hide) visible++
        }
        // A heading goes with the last of its options.
        for (const heading of this.el.querySelectorAll("[data-option-group]")) {
          let next = heading.nextElementSibling
          while (next?.matches("[data-multi-option]") && next.hidden) next = next.nextElementSibling
          const hide = !next?.matches("[data-multi-option]")
          if (heading.hidden !== hide) heading.hidden = hide
        }
        const empty = this.el.querySelector("[data-multi-no-matches]")
        if (empty) {
          const hideEmpty = visible !== 0
          if (empty.hidden !== hideEmpty) empty.hidden = hideEmpty
        }
      }
      this.filterOptions = event => {
        if (!event.target.matches("[data-multi-search]")) return
        event.stopPropagation()
        this.applyFilter()
      }
      this.onChange = event => {
        if (event.target.matches("[data-multi-search]")) {
          event.stopPropagation()
          return
        }
        this.followTick(event)
      }
      this.el.addEventListener("input", this.filterOptions)
      this.el.addEventListener("change", this.onChange)
      this.el.addEventListener("click", this.removeChip)
      this.chipResize = new ResizeObserver(this.scheduleChips)
      this.chipResize.observe(this.el)
      if (this.el.querySelector("[data-multi-search]")?.value) this.applyFilter()
      this.scheduleChips()
    },
    mountServerSearch() {
      this.serverSearch = true
      this.input = this.el.querySelector('[role="combobox"]')
      this.list = this.el.querySelector('[role="listbox"]')
      this.popup = this.el.querySelector('[data-search-popup]')
      this.open = false
      this.active = -1
      // A box focused on arrival (autofocus, or modal initial focus) keeps its
      // list shut until the person types, presses an arrow key, or clicks it.
      this.quiet = (this.input.hasAttribute("autofocus") && !this.input.value)
        || (Boolean(this.el.closest("dialog")) && !this.el.closest("[data-inline-editing]") && document.activeElement === this.input)
      this.wake = () => { this.quiet = false }
      this.current = () => (this.el.dataset.query || "").trim() === this.input.value.trim()
      this.options = () => [...this.list.querySelectorAll('[role="option"]')]
        .filter(option => !option.hidden && !option.parentElement.hidden && (option.hasAttribute("data-create") || this.current()))
      const same = (name, query) => (name || "").trim().toLocaleLowerCase() === query.trim().toLocaleLowerCase()
      this.chips = () => [...this.el.querySelectorAll('[data-selected-chip]')].filter(chip => !chip.hidden)
      this.chosen = query => this.chips().some(chip => same(chip.title, query))
      this.match = query => [...this.list.querySelectorAll('[data-result] [role="option"]')]
        .find(option => same(option.dataset.label, query))
      this.paint = () => {
        const expanded = String(this.open)
        if (this.input.getAttribute("aria-expanded") !== expanded) this.input.setAttribute("aria-expanded", expanded)
        if (this.popup.hidden !== !this.open) this.popup.hidden = !this.open
        const create = this.list.querySelector('[data-create]')
        if (create) {
          const query = this.input.value.trim()
          // No Add row for a name that is already chosen or listed.
          const hide = !query || this.chosen(query) || (this.current() && !!this.match(query))
          if (create.hidden !== hide) create.hidden = hide
          const label = `${this.el.dataset.createLabel} ${query}`
          if (create.textContent !== label) create.textContent = label
        }
        const empty = this.list.querySelector('[data-empty-results]')
        if (empty) {
          const hideEmpty = Boolean(create && !create.hidden)
          if (empty.hidden !== hideEmpty) empty.hidden = hideEmpty
        }
        const stale = !this.current()
        if (this.popup.hasAttribute('data-stale') !== stale) this.popup.toggleAttribute('data-stale', stale)
        const options = this.options()
        const status = this.el.querySelector('[data-result-status]')
        const count = options.filter(option => !option.hasAttribute('data-create')).length
        const selection = this.el.querySelector('[data-selected-count]')?.textContent || ""
        const message = this.current() ? `${count} ${count === 1 ? 'result' : 'results'} available, ${selection}` : `Searching, ${selection}`
        if (status && status.textContent !== message) status.textContent = message
        if (this.active >= options.length) this.active = -1
        this.list.querySelectorAll('[role="option"]').forEach(option => {
          const active = option === options[this.active]
          if (option.classList.contains("bg-brand-surface") !== active) option.classList.toggle("bg-brand-surface", active)
        })
        const option = options[this.active]
        if (option && this.open) {
          if (this.input.getAttribute("aria-activedescendant") !== option.id) this.input.setAttribute("aria-activedescendant", option.id)
        } else if (this.input.hasAttribute("aria-activedescendant")) {
          this.input.removeAttribute("aria-activedescendant")
        }
      }
      this.choose = option => {
        if (!option || option.getAttribute("aria-disabled") === "true") return
        if (option.hasAttribute("data-create")) this.add(this.el.dataset.createEvent, {query: this.input.value.trim()})
        else this.emit(this.el.dataset.pickEvent, {value: option.dataset.value})
        this.close()
      }
      this.close = () => {
        // A pick closes the list: left open it floats over what follows (a
        // dialog's Create button), and a click meant for that lands on an
        // option and takes the pick back. The reply's patch moves the
        // focused box and the transport focuses it again, so that focus must
        // not reopen it; typing, an arrow key or a click on the field does.
        this.open = false
        this.picked = true
        this.active = -1
        this.awaiting = null
        this.input.focus()
        this.paint()
      }
      this.search = onReply => {
        clearTimeout(this.timer)
        this.emit(this.el.dataset.searchEvent, {query: this.input.value, passive: true, onReply})
      }
      const chipValues = () => new Set(this.chips().map(chip => chip.dataset.selectedChip))
      let pendingAdds = 0
      let before
      // Adding what was typed empties the box at once, so the next name starts
      // clean. The text comes back if the reply added no chip, so a refused name
      // can be corrected, unless the person has typed again by then.
      this.add = (event, values) => {
        const typed = this.input.value
        if (pendingAdds === 0) before = chipValues()
        pendingAdds++
        // The owner gets this search first: one sent after a refusal could clear
        // the message that explains it.
        if (!this.current()) this.search()
        clearTimeout(this.timer)
        this.input.value = ""
        this.added = true
        const turn = this.turn = (this.turn || 0) + 1
        this.emit(event, {...values, onReply: reply => {
          // Replies arrive in order. Even a superseded add can change the
          // chips that the next reply must be compared against.
          const after = chipValues()
          const added = reply.type !== "error" && (values.value !== undefined
            ? after.has(values.value)
            : [...after].some(value => !before.has(value)))
          before = after
          pendingAdds--
          // Typing or a later add since then owns the box now.
          if (!this.el.isConnected || turn !== this.turn) return
          this.refused = !added
          this.input.value = added ? "" : typed
          if (added && !this.current()) this.search()
          this.paint()
        }})
      }
      // Enter with no highlighted row, in a picker that can create. It waits for
      // the results of the typed text, so an existing choice is picked rather
      // than made twice.
      this.addTyped = answered => {
        const query = this.input.value.trim()
        if (!query || this.awaiting === query) return
        const already = () => {
          this.input.value = ""
          this.added = true
          this.close()
          if (!this.current()) this.search()
        }
        if (this.chosen(query)) return already()
        if (!answered && !this.current()) {
          this.awaiting = query
          this.search(reply => {
            if (this.awaiting !== query) return
            this.awaiting = null
            if (reply.type !== "error" && this.el.isConnected && this.open) this.addTyped(true)
          })
          return
        }
        const match = this.match(query)
        if (!match) this.choose(this.list.querySelector('[data-create]'))
        // A pick toggles, so one already selected is left alone.
        else if (match.getAttribute("aria-selected") === "true") already()
        else if (match.getAttribute("aria-disabled") !== "true") {
          this.add(this.el.dataset.pickEvent, {value: match.dataset.value})
          this.close()
        }
      }
      this.onInput = event => {
        event.stopPropagation()
        this.wake()
        this.picked = false
        this.turn = (this.turn || 0) + 1
        this.refused = false
        this.added = false
        this.awaiting = null
        this.open = true
        this.active = -1
        this.paint()
        clearTimeout(this.timer)
        this.timer = setTimeout(() => this.search(), 300)
      }
      this.onFocus = () => { if (this.picked || this.quiet || this.input.disabled) return; this.open = true; this.paint() }
      this.onKey = event => {
        // Keys that confirm or move through an input method's candidates are its own.
        if (event.isComposing || event.keyCode === 229) return
        this.wake()
        if (event.key === "ArrowDown" || event.key === "ArrowUp") {
          event.preventDefault()
          this.picked = false
          this.open = true
          this.popup.hidden = false
          const options = this.options()
          const delta = event.key === "ArrowDown" ? 1 : -1
          this.active = options.length ? (this.active < 0 ? (delta > 0 ? 0 : options.length - 1) : (this.active + delta + options.length) % options.length) : -1
          this.paint()
          options[this.active]?.scrollIntoView({block: "nearest"})
        } else if (event.key === "Enter") {
          const creates = !!this.list.querySelector('[data-create]')
          const typed = !!this.input.value.trim()
          // With the list closed Enter submits the form, as in any field. A box
          // that creates holds it back straight after an add, so a second press
          // does not send the form, and over a new name still waiting in it.
          if (!this.open && (!creates || (typed ? this.picked && !this.refused : !this.added))) return
          event.preventDefault()
          if (event.repeat || (!this.open && !typed)) return
          if (!this.open) {
            this.picked = false
            this.open = true
            this.paint()
          } else if (this.active >= 0) this.choose(this.options()[this.active])
          else if (creates) this.addTyped()
        } else if (event.key === "Escape" && this.open) {
          event.preventDefault()
          event.stopPropagation()
          this.open = false
          this.active = -1
          this.awaiting = null
          this.paint()
        }
      }
      this.onClick = event => {
        if (event.target.closest('[data-chip-overflow]')) {
          this.expandedChips = true
          this.el.setAttribute('data-expanded-chips', '')
          this.scheduleChips()
          this.input.focus()
          return
        }
        const remove = event.target.closest('[data-remove]')
        if (remove) {
          if (remove.disabled) return
          const chip = remove.closest('[data-selected-chip]')
          if (chip) {
            chip.hidden = true
            chip.querySelectorAll('input').forEach(i => { i.disabled = true })
            this.scheduleChips()
          }
          this.emit(this.el.dataset.removeEvent, {value: remove.dataset.remove})
          this.input.focus()
          return
        }
        const option = event.target.closest('[role="option"]')
        if (option) this.choose(option)
      }
      this.onPointer = event => {
        if (this.input.disabled) return
        if (event.target.closest('[role="option"]')) event.preventDefault()
        else if (event.target.closest('.ui-multi-field') && !event.target.closest('button, a')) {
          this.wake()
          this.picked = false
          if (event.target !== this.input) this.input.focus()
          if (!this.open) { this.open = true; this.paint() }
        }
      }
      this.shut = () => {
        this.open = false
        this.picked = false
        this.active = -1
        this.awaiting = null
        this.added = false
        this.paint()
      }
      this.outside = outsideWatch(this.el, () => { if (this.open && this.el.isConnected) this.shut() })
      this.onFocusOut = event => {
        if (this.outside.pressed) return
        if (event.relatedTarget && this.el.contains(event.relatedTarget)) return
        this.wake()
        requestAnimationFrame(() => {
          if (!this.outside.pressed && !this.el.contains(document.activeElement)) this.shut()
        })
      }
      this.onChange = event => event.stopPropagation()
      this.input.addEventListener("input", this.onInput)
      this.input.addEventListener("change", this.onChange)
      this.input.addEventListener("focus", this.onFocus)
      this.input.addEventListener("keydown", this.onKey)
      this.el.addEventListener("click", this.onClick)
      this.el.addEventListener("pointerdown", this.onPointer)
      this.el.addEventListener("focusout", this.onFocusOut)
      this.outside.start()
      this.paintChips = () => {
        if (this.expandedChips && !this.el.hasAttribute('data-expanded-chips')) this.el.setAttribute('data-expanded-chips', '')
        const row = this.el.querySelector('.ui-multi-chips')
        if (!row || !row.clientWidth) return
        const chips = [...row.querySelectorAll('[data-selected-chip]')].filter(chip => !chip.hidden)
        const marker = row.querySelector('[data-chip-overflow]')
        const gap = parseFloat(getComputedStyle(row).columnGap) || 0
        const budget = row.clientWidth - 96 - 16 - gap * 2
        let used = 0
        let visible = 0
        for (const chip of chips) {
          const width = chip.getBoundingClientRect().width
          const fits = this.expandedChips || this.el.hasAttribute('data-wrap-chips') || used + width + (visible ? gap : 0) <= budget
          if (fits) { used += width + (visible ? gap : 0); visible++ }
          if (chip.hasAttribute('data-overflow') !== !fits) chip.toggleAttribute('data-overflow', !fits)
          if (chip.getAttribute('aria-hidden') !== String(!fits)) chip.setAttribute('aria-hidden', String(!fits))
        }
        const hidden = visible === chips.length
        if (marker.hidden !== hidden) marker.hidden = hidden
        const title = hidden ? '' : `${chips.length - visible} more selected`
        if (marker.title !== title) marker.title = title
        if (!hidden) {
          const ariaLabel = `Show ${chips.length - visible} more selected`
          if (marker.getAttribute('aria-label') !== ariaLabel) marker.setAttribute('aria-label', ariaLabel)
        }
      }
      this.scheduleChips = () => {
        if (this.frame) return
        this.frame = requestAnimationFrame(() => { this.frame = null; this.paintChips() })
      }
      this.resize = new ResizeObserver(this.scheduleChips)
      this.resize.observe(this.el)
      this.paint()
      this.scheduleChips()
    },
    updated() {
      if (this.serverSearch) {
        this.paint?.()
        this.scheduleChips?.()
      } else {
        this.applyFilter?.()
        this.scheduleChips?.()
      }
    },
    destroyed() {
      if (this.serverSearch) {
        this.resize?.disconnect()
        cancelAnimationFrame(this.frame)
        clearTimeout(this.timer)
        this.outside?.stop()
        this.input?.removeEventListener("input", this.onInput)
        this.input?.removeEventListener("change", this.onChange)
        this.input?.removeEventListener("focus", this.onFocus)
        this.input?.removeEventListener("keydown", this.onKey)
        this.el.removeEventListener("click", this.onClick)
        this.el.removeEventListener("pointerdown", this.onPointer)
        this.el.removeEventListener("focusout", this.onFocusOut)
      } else {
        DisclosureDismiss.destroyed.call(this)
        this.chipResize?.disconnect()
        cancelAnimationFrame(this.chipFrame)
        this.el.removeEventListener("click", this.removeChip)
        this.el.removeEventListener("change", this.onChange)
        this.el.removeEventListener("input", this.filterOptions)
      }
    },
  }

  for (const [name, hook] of Object.entries({DisclosureDismiss, MultiSelect})) {
    window.BilibiUI.registerHook(name, hook)
  }
})()
