// Browser behaviour for the shared form controls in templates/forms.html:
// CodeInput, ColourInput, Combobox, SecretReveal, SecretClear, SecretStored and
// DisclosureDismiss, MultiSelect, LocationAction, FilterSheet, DateInput (plus the dashboard's DashboardSort and the form Fold).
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

  // Select-only colour combobox. The native select is the only submitted
  // control, including when JavaScript is unavailable. The closed field and
  // each option show the name inside that colour's banner chip. Unlike a
  // searchable combobox, typing moves focus among named colours without
  // editing the value.
  const ColourInput = {
    mounted() {
      this.select = this.el.querySelector('[data-colour-select]')
      this.trigger = this.el.querySelector('[data-colour-trigger]')
      this.list = this.el.querySelector('[role="listbox"]')
      this.label = this.el.querySelector('label')
      this.open = false
      this.active = 0
      this.query = ''
      this.options = () => Array.from(this.list.querySelectorAll('[role="option"]'))
      this.sync = () => {
        this.select.hidden = true
        this.trigger.hidden = false
        this.trigger.disabled = this.select.matches(':disabled') || this.select.hasAttribute('readonly')
        if (this.trigger.disabled) this.open = false
        this.label.htmlFor = this.trigger.id
        const options = this.options()
        const selected = options.find(option => option.dataset.value === this.select.value) || options[0]
        // The shared observer calls updated after child changes. Keep this
        // repaint idempotent or an unchanged preview would update forever.
        const preview = this.el.querySelector('[data-colour-preview]')
        const chip = selected.querySelector('[data-option-label]')
        const text = chip.textContent
        if (preview.textContent !== text) preview.textContent = text
        if (preview.className !== chip.className) preview.className = chip.className
        options.forEach(option => option.setAttribute('aria-selected', String(option === selected)))
        if (!this.open) this.active = options.indexOf(selected)
        this.active = Math.min(this.active, options.length - 1)
        this.paint()
      }
      this.paint = () => {
        this.trigger.setAttribute('aria-expanded', String(this.open))
        this.list.hidden = !this.open
        this.options().forEach((option, index) => option.toggleAttribute('data-active', this.open && index === this.active))
        if (this.open) {
          const option = this.options()[this.active]
          this.trigger.setAttribute('aria-activedescendant', option.id)
          option.scrollIntoView({block: 'nearest'})
        } else this.trigger.removeAttribute('aria-activedescendant')
      }
      this.setOpen = open => {
        this.open = open && !this.trigger.disabled
        this.query = ''
        this.active = Math.max(0, this.options().findIndex(option => option.dataset.value === this.select.value))
        this.paint()
      }
      this.commit = option => {
        if (this.trigger.disabled) return
        this.select.value = option.dataset.value
        this.setOpen(false)
        this.sync()
        this.select.dispatchEvent(new Event('input', {bubbles: true}))
        this.select.dispatchEvent(new Event('change', {bubbles: true}))
      }
      this.onClick = () => this.setOpen(!this.open)
      this.onKey = event => {
        const count = this.options().length
        if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
          event.preventDefault()
          const wasOpen = this.open
          if (!wasOpen) this.setOpen(true)
          if (event.key === 'Home') this.active = 0
          else if (event.key === 'End') this.active = count - 1
          else if (wasOpen) this.active = (this.active + (event.key === 'ArrowDown' ? 1 : -1) + count) % count
          this.paint()
        } else if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault()
          if (this.open) this.commit(this.options()[this.active])
          else this.setOpen(true)
        } else if (event.key === 'Escape' && this.open) {
          event.preventDefault()
          event.stopPropagation()
          this.setOpen(false)
        } else if (event.key === 'Tab') this.setOpen(false)
        else if (event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey) {
          event.preventDefault()
          if (!this.open) this.setOpen(true)
          clearTimeout(this.queryTimer)
          this.query += event.key.toLocaleLowerCase()
          const match = this.options().findIndex(option => option.textContent.trim().toLocaleLowerCase().startsWith(this.query))
          if (match >= 0) this.active = match
          this.paint()
          this.queryTimer = setTimeout(() => { this.query = '' }, 700)
        }
      }
      this.onOption = event => {
        const option = event.target.closest('[role="option"]')
        if (option && this.list.contains(option)) this.commit(option)
      }
      this.onPointer = event => {
        if (event.target.closest('[role="option"]')) event.preventDefault()
      }
      this.onOutside = event => { if (!this.el.contains(event.target)) this.setOpen(false) }
      this.onBlur = event => { if (!this.el.contains(event.relatedTarget)) this.setOpen(false) }
      this.onReset = () => { this.resetTimer = setTimeout(() => { this.setOpen(false); this.sync() }, 0) }
      this.onChange = () => this.sync()
      this.form = this.select.form
      this.trigger.addEventListener('click', this.onClick)
      this.trigger.addEventListener('keydown', this.onKey)
      this.list.addEventListener('pointerdown', this.onPointer)
      this.list.addEventListener('click', this.onOption)
      this.el.addEventListener('focusout', this.onBlur)
      this.select.addEventListener('change', this.onChange)
      this.form?.addEventListener('reset', this.onReset)
      document.addEventListener('pointerdown', this.onOutside)
      this.sync()
    },
    updated() { this.sync() },
    destroyed() {
      clearTimeout(this.queryTimer)
      clearTimeout(this.resetTimer)
      this.trigger.removeEventListener('click', this.onClick)
      this.trigger.removeEventListener('keydown', this.onKey)
      this.list.removeEventListener('pointerdown', this.onPointer)
      this.list.removeEventListener('click', this.onOption)
      this.el.removeEventListener('focusout', this.onBlur)
      this.select.removeEventListener('change', this.onChange)
      this.form?.removeEventListener('reset', this.onReset)
      document.removeEventListener('pointerdown', this.onOutside)
    }
  }

  // Shared popup and keyboard interaction for both combobox modes.
  // RecordPicker's server-search mode lets the named query bubble to the
  // owner's debounced form and emits its existing pick event. Results carry
  // the query that produced them, so an older reply cannot offer stale picks.
  // It keeps the typed query on close; the owner renders the chosen pill.
  // A toolbar combobox (templates/lists.html) is the same mode beside a hidden
  // value: its first page opens on focus, a pick fills that value, and text
  // typed and not picked is cleared on close, as the empty box shows the
  // held choice.
  //
  // The ordinary combobox filters its fixed vocabulary locally:
  // The server owns the hidden form value and the option vocabulary. This hook
  // owns only the transient query, open state and active option, so typing
  // does not cause a round trip or lose the caret: the filter input's own
  // input and change events stop here, before an enclosing form hears them. A
  // choice is committed by copying its value to the hidden input and
  // dispatching a normal bubbling change event; forms therefore keep their
  // existing change and submit contracts. Typing highlights the first match,
  // and Enter while the list is open commits the highlighted option or, with
  // none, does nothing, so it never submits the form.
  const Combobox = {
    mounted() {
      this.input = this.el.querySelector('[role="combobox"]')
      this.serverSearch = this.el.hasAttribute("data-server-search")
      this.valueInput = document.getElementById(this.el.dataset.valueId)
      this.listbox = this.el.querySelector('[role="listbox"]')
      this.noMatches = this.el.querySelector('[id$="-no-matches"]')
      this.clearButton = this.el.querySelector('[id$="-clear"]')
      this.open = false
      this.editing = false
      this.activeIndex = -1
      this.selectedValue = this.valueInput?.value || this.el.dataset.selectedValue || ""
      this.selectedLabel = this.input?.value || ""

      this.options = () => Array.from(this.listbox?.querySelectorAll('[role="option"]') || [])

      this.createOptions = () => this.options().filter(option => option.hasAttribute("data-create"))

      this.createOption = () => this.createOptions()[0] || null

      this.createPrefixes = () => {
        const prefixes = this.createOptions().map(option => option.dataset.createPrefix).filter(Boolean)
        if (!prefixes.length && this.el.dataset.createPrefix) prefixes.push(this.el.dataset.createPrefix)
        return prefixes
      }

      this.filteredOptions = () => this.options().filter(option => !option.hidden)

      this.setOpen = open => {
        // An empty server search offers nothing, unless the owner rendered
        // choices for it (a toolbar or inline combobox's first page).
        const openEmpty = this.el.hasAttribute("data-open-on-focus")
        if (this.serverSearch && !this.input.value.trim()
          && (this.el.dataset.searchQuery !== "" || (!this.options().length && !openEmpty))) open = false
        this.open = open
        this.input.setAttribute("aria-expanded", String(open))
        this.listbox.hidden = !open

        if (!open) {
          this.input.removeAttribute("aria-activedescendant")
          this.activeIndex = -1
        }
      }

      this.applyFilter = () => {
        const selectionIsActive = this.input.selectionStart === 0 &&
          this.input.selectionEnd === this.input.value.length
        const query = selectionIsActive ? "" : this.input.value.trim().toLocaleLowerCase()
        const options = this.options()
        const creates = this.createOptions()
        const typed = this.input.value.trim()

        options.forEach(option => {
          if (option.hasAttribute("data-create")) return
          if (this.serverSearch) {
            option.hidden = this.input.value !== this.el.dataset.searchQuery
            return
          }
          const label = option.dataset.label.toLocaleLowerCase()
          const value = option.dataset.value.toLocaleLowerCase()
          option.hidden = query !== "" && !label.includes(query) && !value.includes(query)
        })
        // A group heading shows while one of its options does. Write only
        // on change: a hook's own writes report `updated` back to it.
        this.listbox.querySelectorAll("[data-option-group]").forEach(heading => {
          const hidden = !options.some(option => !option.hidden
            && option.dataset.group === heading.dataset.optionGroup)
          if (heading.hidden !== hidden) heading.hidden = hidden
        })

        // The typed name becomes a choice only when no option already
        // carries it, so an existing record is always linked instead.
        const exact = options.some(option => !option.hasAttribute("data-create")
          && [option.dataset.name, option.dataset.label]
            .some(text => (text || "").toLocaleLowerCase() === query))
        const showCreate = !this.serverSearch && query !== "" && !exact
        creates.forEach(create => {
          create.hidden = !showCreate
          create.parentElement.hidden = !showCreate
          if (!showCreate) return
          const prefix = create.dataset.createPrefix || this.el.dataset.createPrefix || ""
          const label = create.dataset.createLabel || this.el.dataset.createLabel || ""
          create.dataset.value = prefix + typed
          create.dataset.label = typed
          create.dataset.name = typed
          // A child-list write reports `updated` back to this hook, so
          // write the label only when it really changes.
          const text = `${label} “${typed}”`
          const span = create.querySelector("span")
          if (span.textContent !== text) span.textContent = text
        })
        const empty = this.el.querySelector('[id$="-empty"]')
        if (empty && !this.serverSearch) {
          const hideEmpty = showCreate
          if (empty.hidden !== hideEmpty) empty.hidden = hideEmpty
        }

        const filtered = this.filteredOptions()
        const realCount = options.filter(option => !option.hasAttribute("data-create")).length
        this.noMatches.hidden = this.serverSearch || realCount === 0 || filtered.length !== 0 || showCreate
        if (this.serverSearch) {
          const empty = this.el.querySelector('[id$="-empty"]')
          if (empty) empty.hidden = this.input.value !== this.el.dataset.searchQuery
          if (this.open && this.activeIndex < 0 && filtered.length && this.input.value) this.activeIndex = 0
        }

        if (this.activeIndex >= filtered.length) this.activeIndex = filtered.length - 1
        this.renderActive()
      }

      this.renderActive = () => {
        const filtered = this.filteredOptions()

        this.options().forEach(option => {
          const active = filtered[this.activeIndex] === option
          option.classList.toggle("bg-brand-surface", active)
          option.setAttribute("aria-selected", String(option.dataset.value === this.selectedValue))
        })

        const active = filtered[this.activeIndex]
        if (active) {
          this.input.setAttribute("aria-activedescendant", active.id)
          active.scrollIntoView({block: "nearest"})
        } else {
          this.input.removeAttribute("aria-activedescendant")
        }
      }

      this.openList = selectQuery => {
        if (!this.serverSearch && this.valueInput) this.selectedValue = this.valueInput.value
        if (!this.open) {
          this.setOpen(true)
          this.activeIndex = -1
          if (selectQuery && !this.serverSearch) this.input.select()
        }

        this.applyFilter()
      }

      // The box shows the name with its code muted and italic through a
      // display layer over the plain input, which stays the accessible value,
      // until the person edits (`data-editing`). Write only on change: a hook child-list write reports `updated`.
      this.setEditing = editing => {
        this.editing = editing
        if (this.el.hasAttribute("data-editing") !== editing) {
          this.el.toggleAttribute("data-editing", editing)
        }
      }

      this.renderDisplay = option => {
        this.setEditing(false)
        const display = this.el.querySelector("[data-combobox-display]")
        if (!display) return
        const [name, detail] = display.children
        const nextName = option?.dataset.name || ""
        const nextDetail = option?.dataset.detail || ""
        if (name.textContent !== nextName) name.textContent = nextName
        if (detail.textContent !== nextDetail) detail.textContent = nextDetail
        if (this.el.hasAttribute("data-detailed") !== (nextDetail !== "")) {
          this.el.toggleAttribute("data-detailed", nextDetail !== "")
        }
      }

      this.restore = () => {
        this.selectedValue = this.valueInput?.value || this.el.dataset.selectedValue || ""
        if (this.serverSearch) {
          // A toolbar combobox shows its held choice in the empty box, so
          // text typed and not picked leaves with the list.
          if (this.valueInput && this.input.value) {
            this.input.value = ""
            this.input.dispatchEvent(new Event("change", {bubbles: true}))
          }
          return
        }
        // A live patch restores the server's blank create rows; refill the
        // one whose prefix the held choice carries, so the box and the
        // hidden value still agree.
        const held = this.createOptions()
          .map(create => ({
            create,
            prefix: create.dataset.createPrefix || (create === this.createOption() ? (this.el.dataset.createPrefix || "") : ""),
            label: create.dataset.createLabel || (create === this.createOption() ? (this.el.dataset.createLabel || "") : ""),
          }))
          .filter(row => row.prefix && this.selectedValue.startsWith(row.prefix))
          .sort((a, b) => b.prefix.length - a.prefix.length)[0]
        if (held) {
          const name = this.selectedValue.slice(held.prefix.length)
          held.create.dataset.value = this.selectedValue
          held.create.dataset.label = name
          held.create.dataset.name = name
          held.create.hidden = false
          held.create.parentElement.hidden = false
          const text = `${held.label} “${name}”`
          const span = held.create.querySelector("span")
          if (span.textContent !== text) span.textContent = text
        }
        const nameField = this.choiceNameField()
        const selected = this.options().find(option => option.dataset.value === this.selectedValue
          && (!nameField || option.dataset.name === nameField.value))
        if (!selected && nameField) this.selectedValue = ""
        this.selectedLabel = selected?.dataset.label || ""
        this.input.value = this.selectedLabel
        this.renderDisplay(selected)
      }

      this.close = () => {
        this.restore()
        this.setOpen(false)
      }

      this.choiceNameField = () => {
        if (!this.input.dataset.choiceNameField) return null
        const field = this.input.form?.elements.namedItem(this.input.dataset.choiceNameField)
        return field instanceof HTMLInputElement && field.hidden ? field : null
      }

      this.setChoiceName = name => {
        const field = this.choiceNameField()
        if (field) field.value = name
      }

      this.resetSelection = () => {
        this.selectedValue = ""
        this.selectedLabel = ""
        this.input.value = ""
        this.valueInput.value = ""
        this.setChoiceName("")
        this.renderDisplay(null)
      }

      this.onDependentReset = () => {
        this.resetSelection()
        this.setOpen(false)
        this.options().forEach(option => option.remove())
        this.clearButton?.remove()
        this.applyFilter()
      }

      this.notifyChoice = cleared => {
        const name = this.input.dataset.clearIntentField
        if (name) {
          const field = this.input.form?.elements.namedItem(name)
          if (field instanceof HTMLInputElement && field.type === "hidden") field.value = String(cleared)
        }
        this.valueInput.dispatchEvent(new Event("input", {bubbles: true}))
        this.valueInput.dispatchEvent(new Event("change", {bubbles: true}))
      }

      this.commit = option => {
        if (!option) return

        if (this.serverSearch) {
          this.setOpen(false)
          const field = this.el.closest('[data-record-picker-form]')?.querySelector('input[type="hidden"]')
          if (field) {
            field.value = option.dataset.value
            this.input.value = ''
            field.dispatchEvent(new Event('change', {bubbles: true}))
            return
          }
          // The pick is the one event for this choice: the query typed to find
          // the record must not also reach a change form (live.js).
          document.dispatchEvent(new CustomEvent("bilibi:picked", {detail: this.input}))
          this.emit(this.el.dataset.pickEvent, {record: option.dataset.value, key: this.el.dataset.key})
          return
        }
        if (this.selectedValue !== option.dataset.value && this.input.dataset.clearOnChoiceChange) {
          const dependent = this.input.form?.elements.namedItem(this.input.dataset.clearOnChoiceChange)
          if (dependent instanceof HTMLInputElement && dependent.hidden) {
            dependent.value = ""
            dependent.closest('[data-hook="Combobox"]')?.dispatchEvent(new Event("bilibi:reset-choice"))
          }
        }
        this.selectedValue = option.dataset.value
        this.selectedLabel = option.dataset.label
        this.input.value = this.selectedLabel
        this.valueInput.value = this.selectedValue
        this.setChoiceName(option.dataset.name || "")
        this.renderDisplay(option)
        this.setOpen(false)
        this.notifyChoice(false)
      }

      this.cancel = () => {
        const wasOpen = this.open
        this.close()

        if (!wasOpen || !this.el.dataset.cancelEvent) return

        this.emit(this.el.dataset.cancelEvent)
      }

      this.leave = () => {
        const filtered = this.filteredOptions()
        const only = filtered.length === 1 ? filtered[0] : null
        if (only && only.hasAttribute("data-create")) this.commit(only)
        else this.cancel()
      }

      this.onInput = event => {
        if (!this.serverSearch) event.stopPropagation()
        // Text edited after choosing to create a name no longer means it.
        if (this.createPrefixes().some(prefix => this.selectedValue.startsWith(prefix))
          && this.input.value.trim() !== this.selectedLabel) {
          this.selectedValue = ""
          this.valueInput.value = ""
        }
        this.setEditing(true)
        if (!this.open) this.setOpen(true)
        this.activeIndex = 0
        this.applyFilter()
      }
      this.onChange = event => { if (!this.serverSearch) event.stopPropagation() }
      // A box focused on arrival (autofocus, or browser modal initial focus on
      // the first control even when prefilled) keeps its list shut until the
      // person types, presses an arrow key, or clicks the box, so it never
      // covers fields underneath on open. Inline editors are exempt because the
      // user explicitly opened the cell to edit it.
      this.quiet = (this.input.hasAttribute("autofocus") && !this.input.value)
        || (Boolean(this.el.closest("dialog")) && !this.el.closest("[data-inline-editing]") && document.activeElement === this.input)
      this.wake = () => { this.quiet = false }
      this.onFocus = () => { if (!this.quiet) this.openList(true) }
      this.onInputPointerDown = () => {
        const wasQuiet = this.quiet
        this.wake()
        if (wasQuiet && document.activeElement === this.input) this.openList(true)
      }
      this.onKeyDown = event => {
        this.wake()
        const filtered = this.filteredOptions()

        if (event.key === "ArrowDown" || event.key === "ArrowUp") {
          event.preventDefault()
          this.openList(false)
          const delta = event.key === "ArrowDown" ? 1 : -1
          this.activeIndex = filtered.length === 0
            ? -1
            : this.activeIndex < 0
              ? (delta === 1 ? 0 : filtered.length - 1)
              : (this.activeIndex + delta + filtered.length) % filtered.length
          this.renderActive()
        } else if (event.key === "Enter") {
          if (this.open) {
            event.preventDefault()
            this.commit(filtered[this.activeIndex])
          } else if (this.serverSearch && this.el.hasAttribute("data-open-on-focus")) {
            event.preventDefault()
          }
        } else if (event.key === "Escape") {
          if (this.open) {
            event.preventDefault()
            event.stopPropagation()
            this.cancel()
          }
        }
      }

      this.onOptionMouseDown = event => {
        event.preventDefault()
        this.commit(event.currentTarget)
      }

      this.bindOptions = () => {
        this.options().forEach(option => {
          option.removeEventListener("mousedown", this.onOptionMouseDown)
          option.addEventListener("mousedown", this.onOptionMouseDown)
        })
      }

      this.bindClear = () => {
        this.clearButton?.removeEventListener("mousedown", this.onClearMouseDown)
        this.clearButton?.removeEventListener("click", this.onClear)
        this.clearButton = this.el.querySelector('[id$="-clear"]')
        this.clearButton?.addEventListener("mousedown", this.onClearMouseDown)
        this.clearButton?.addEventListener("click", this.onClear)
      }

      this.onDocumentPointerDown = event => {
        if (!this.el.contains(event.target) && this.open) this.leave()
      }

      this.onFocusOut = event => {
        if (event.relatedTarget && this.el.contains(event.relatedTarget)) return
        this.wake()
        requestAnimationFrame(() => {
          if (this.open && !this.el.contains(document.activeElement)) this.leave()
        })
      }

      this.onClear = event => {
        event.preventDefault()
        if (this.serverSearch && this.el.dataset.clearEvent) {
          this.setOpen(false)
          this.emit(this.el.dataset.clearEvent, {key: this.el.dataset.key})
          return
        }
        this.resetSelection()
        this.notifyChoice(true)
        this.input.focus()
        this.openList(false)
      }

      this.onClearMouseDown = event => event.preventDefault()

      this.input.addEventListener("input", this.onInput)
      this.input.addEventListener("change", this.onChange)
      this.input.addEventListener("focus", this.onFocus)
      this.input.addEventListener("pointerdown", this.onInputPointerDown)
      this.input.addEventListener("keydown", this.onKeyDown)
      this.el.addEventListener("focusout", this.onFocusOut)
      this.el.addEventListener("bilibi:reset-choice", this.onDependentReset)
      this.bindOptions()
      this.bindClear()
      document.addEventListener("pointerdown", this.onDocumentPointerDown)

      if (this.choiceNameField()) this.restore()
      this.applyFilter()
      if (document.activeElement === this.input && !this.quiet) this.openList(true)
    },

    updated() {
      this.bindOptions()
      this.bindClear()
      if (!this.open) this.restore()
      else this.setEditing(this.editing)
      this.setOpen(this.open)
      this.applyFilter()
    },

    destroyed() {
      this.input.removeEventListener("input", this.onInput)
      this.input.removeEventListener("change", this.onChange)
      this.input.removeEventListener("focus", this.onFocus)
      this.input.removeEventListener("pointerdown", this.onInputPointerDown)
      this.input.removeEventListener("keydown", this.onKeyDown)
      this.el.removeEventListener("focusout", this.onFocusOut)
      this.el.removeEventListener("bilibi:reset-choice", this.onDependentReset)
      this.options().forEach(option => option.removeEventListener("mousedown", this.onOptionMouseDown))
      this.clearButton?.removeEventListener("click", this.onClear)
      this.clearButton?.removeEventListener("mousedown", this.onClearMouseDown)
      document.removeEventListener("pointerdown", this.onDocumentPointerDown)
    },
  }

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
  const DisclosureDismiss = {
    mounted() {
      this.pressing = false
      this.outsidePress = false
      this.outsideTimer = null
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

      this.onClickAway = e => {
        this.outsidePress = false
        if (!this.el.contains(e.target)) this.dismiss()
      }

      this.onOutsidePointerDown = e => {
        this.outsidePress = !this.el.contains(e.target)
      }

      this.onOutsidePointerEnd = () => {
        if (!this.outsidePress) return
        clearTimeout(this.outsideTimer)
        this.outsideTimer = setTimeout(() => {
          this.outsidePress = false
          if (this.el.isConnected && this.isOpen() && !this.el.contains(document.activeElement)) {
            this.dismiss()
          }
        }, 0)
      }

      this.onFocusOut = e => {
        if (this.keepOnBlur) return

        if (this.pressing) {
          this.pressing = false
          return
        }

        if (this.outsidePress) return

        if (e.relatedTarget && this.el.contains(e.relatedTarget)) return

        this.dismiss()
      }

      this.syncListeners = () => {
        const open = this.isOpen()
        if (open === this.listening) return

        this.listening = open

        if (open) {
          window.addEventListener("keydown", this.onKeyDown, true)
          if (this.clickAway) {
            document.addEventListener("pointerdown", this.onOutsidePointerDown, true)
            window.addEventListener("pointerup", this.onOutsidePointerEnd, true)
            window.addEventListener("pointercancel", this.onOutsidePointerEnd, true)
            document.addEventListener("click", this.onClickAway)
          }
        } else {
          this.outsidePress = false
          clearTimeout(this.outsideTimer)
          window.removeEventListener("keydown", this.onKeyDown, true)
          document.removeEventListener("pointerdown", this.onOutsidePointerDown, true)
          window.removeEventListener("pointerup", this.onOutsidePointerEnd, true)
          window.removeEventListener("pointercancel", this.onOutsidePointerEnd, true)
          document.removeEventListener("click", this.onClickAway)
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
      clearTimeout(this.outsideTimer)
      this.el.removeEventListener("click", this.onClose)
      window.removeEventListener("keyup", this.onEscapeUp, true)
      this.trigger.removeEventListener("click", this.toggle)
      this.el.removeEventListener("pointerdown", this.onPointerDown)
      this.el.removeEventListener("focusout", this.onFocusOut)
      window.removeEventListener("keydown", this.onKeyDown, true)
      document.removeEventListener("pointerdown", this.onOutsidePointerDown, true)
      window.removeEventListener("pointerup", this.onOutsidePointerEnd, true)
      window.removeEventListener("pointercancel", this.onOutsidePointerEnd, true)
      document.removeEventListener("click", this.onClickAway)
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
        if (count && count.textContent !== `(${ticked} selected)`) count.textContent = `(${ticked} selected)`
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
      this.outsidePress = false
      this.outsideTimer = null
      this.onOutsidePointerDown = event => {
        this.outsidePress = !this.el.contains(event.target)
      }
      this.onOutsidePointerEnd = () => {
        if (!this.outsidePress) return
        clearTimeout(this.outsideTimer)
        this.outsideTimer = setTimeout(() => {
          this.outsidePress = false
          if (this.el.isConnected && this.open && !this.el.contains(document.activeElement)) {
            this.open = false
            this.picked = false
            this.active = -1
            this.awaiting = null
            this.added = false
            this.paint()
          }
        }, 0)
      }
      this.onDocumentClick = event => {
        this.outsidePress = false
        if (this.open && !this.el.contains(event.target)) {
          this.open = false
          this.picked = false
          this.active = -1
          this.awaiting = null
          this.added = false
          this.paint()
        }
      }
      this.onFocusOut = event => {
        if (this.outsidePress) return
        if (event.relatedTarget && this.el.contains(event.relatedTarget)) return
        this.wake()
        requestAnimationFrame(() => {
          if (!this.outsidePress && !this.el.contains(document.activeElement)) { this.open = false; this.picked = false; this.active = -1; this.awaiting = null; this.added = false; this.paint() }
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
      document.addEventListener("pointerdown", this.onOutsidePointerDown, true)
      window.addEventListener("pointerup", this.onOutsidePointerEnd, true)
      window.addEventListener("pointercancel", this.onOutsidePointerEnd, true)
      document.addEventListener("click", this.onDocumentClick)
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
        clearTimeout(this.outsideTimer)
        document.removeEventListener("pointerdown", this.onOutsidePointerDown, true)
        window.removeEventListener("pointerup", this.onOutsidePointerEnd, true)
        window.removeEventListener("pointercancel", this.onOutsidePointerEnd, true)
        document.removeEventListener("click", this.onDocumentClick)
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

  // Drag-to-reorder for the dashboard widget grid.
  // Server-driven: the hook only computes the DOM order after a drop and
  // reports it as `reorder_widgets`; the dashboard validates the order is a
  // permutation of its current widget ids before persisting anything, so a
  // stale or forged report changes nothing. Dragging starts only from a card's
  // drag handle (the one draggable control); HTML5 drag and drop has no touch
  // support, so the move buttons remain the accessible reorder path.
  const DashboardSort = {
    mounted() {
      this.dragged = null
      this.onDragStart = event => {
        const item = event.target.closest("[data-widget-id]")
        if (!item || !this.el.contains(item)) return
        this.dragged = item
        event.dataTransfer.effectAllowed = "move"
        event.dataTransfer.setData("text/plain", item.dataset.widgetId)
        item.classList.add("opacity-40")
      }
      this.onDragOver = event => {
        if (!this.dragged) return
        event.preventDefault()
        event.dataTransfer.dropEffect = "move"
        const target = event.target.closest("[data-widget-id]")
        if (!target || target === this.dragged || !this.el.contains(target)) return
        // Before or after the hovered card by the pointer's half of it
        // (horizontal when dragging within the same row, vertical across rows),
        // so the card follows the cursor the way people expect.
        const rect = target.getBoundingClientRect()
        const draggedRect = this.dragged.getBoundingClientRect()
        const sameRow = Math.abs(draggedRect.top - rect.top) < Math.min(draggedRect.height, rect.height) / 2
        const before = sameRow
          ? event.clientX < rect.left + rect.width / 2
          : event.clientY < rect.top + rect.height / 2
        target.parentNode.insertBefore(this.dragged, before ? target : target.nextSibling)
      }
      this.onDrop = event => {
        if (this.dragged) event.preventDefault()
      }
      this.onDragEnd = () => {
        if (!this.dragged) return
        this.dragged.classList.remove("opacity-40")
        this.dragged = null
        this.emit("reorder_widgets", {ids: this.widgetIds()})
      }
      this.widgetIds = () =>
        [...this.el.querySelectorAll(":scope > [data-widget-id]")].map(item => item.dataset.widgetId)
      this.el.addEventListener("dragstart", this.onDragStart)
      this.el.addEventListener("dragover", this.onDragOver)
      this.el.addEventListener("drop", this.onDrop)
      this.el.addEventListener("dragend", this.onDragEnd)
    },

    destroyed() {
      this.el.removeEventListener("dragstart", this.onDragStart)
      this.el.removeEventListener("dragover", this.onDragOver)
      this.el.removeEventListener("drop", this.onDrop)
      this.el.removeEventListener("dragend", this.onDragEnd)
    },
  }

  // A Fold (components.html `fold`) is a native details whose open state the
  // person owns; the patcher leaves it alone. The server marks data-open when
  // the fold must show (an error inside it), and this opens it on that change
  // only, so closing it again by hand sticks until the next new reason.
  const Fold = {
    mounted() {
      this.forced = this.el.hasAttribute("data-open")
    },

    updated() {
      const forced = this.el.hasAttribute("data-open")
      if (forced && !this.forced && !this.el.open) this.el.open = true
      this.forced = forced
    },
  }

  // The browser half of forms.html `location_action`. The wrapper carries the event, its
  // `data-value-*` values (live.js's spelling for a button's values), the
  // working labels, the timeout and the server's `data-disabled`; the shared
  // button inside it is what the person clicks. A click puts the button in the
  // transport's busy shape (disabled, aria-busy and data-live-busy, so a patch
  // leaves its text and state alone) with the `working` label while the
  // browser locates, swaps in `sending` once the event is raised and settles
  // it when the page answers, taking the server's disabled state from the
  // wrapper. The busy spell is kept here, not in attributes: a patch makes a
  // busy control's data-* attributes follow the server (the reply's patch
  // strips the marker before onReply runs), so updated() re-holds the shape,
  // writing only what differs. One event per click: the values plus latitude,
  // longitude and accuracy, or the values plus outcome permission_denied (the
  // person or the browser refused), unavailable (no geolocation, no fix in
  // time, or no numbers) or insecure_context (an http page off localhost,
  // where the browser offers no geolocation). A position that arrives after
  // the control left the page is dropped; one raised while the socket is
  // down is queued by live.js.
  const LocationAction = {
    mounted() {
      this.generation = 0
      this.pending = null
      this.onClick = event => {
        const button = event.target.closest("button")
        if (!button || button.disabled || this.pending || !this.el.contains(button)) return
        const generation = ++this.generation
        const current = () => this.el.isConnected && this.generation === generation
        this.pending = {button, text: button.textContent, label: this.el.dataset.working || button.textContent}
        this.hold()
        const raise = values => {
          if (!current()) return
          if (this.el.dataset.sending) {
            this.pending.label = this.el.dataset.sending
            this.hold()
          }
          this.emit(this.el.dataset.event, {...this.values(), ...values, onReply: () => {
            if (current()) this.settle()
          }})
        }
        const failed = outcome => raise({outcome})
        if (!window.isSecureContext) return failed("insecure_context")
        if (!navigator.geolocation) return failed("unavailable")
        try {
          navigator.geolocation.getCurrentPosition(position => {
            const {latitude, longitude, accuracy} = position.coords || {}
            if (!Number.isFinite(latitude) || !Number.isFinite(longitude)) return failed("unavailable")
            raise(Number.isFinite(accuracy) ? {latitude, longitude, accuracy} : {latitude, longitude})
          }, error => failed(error && error.code === 1 ? "permission_denied" : "unavailable"),
          {enableHighAccuracy: true, maximumAge: 0, timeout: Number(this.el.dataset.timeout) || 15000})
        } catch (_error) {
          failed("unavailable")
        }
      }
      this.el.addEventListener("click", this.onClick)
    },

    // data-value-clock_type="in" is {clock_type: "in"}, as live.js reads a button.
    values() {
      const values = {}
      for (const [key, value] of Object.entries(this.el.dataset)) {
        if (key.startsWith("value") && key.length > 5) values[key[5].toLowerCase() + key.slice(6)] = value
      }
      return values
    },

    hold() {
      const {button, label} = this.pending
      if (button.textContent !== label) button.textContent = label
      if (!button.disabled) button.disabled = true
      if (button.getAttribute("aria-busy") !== "true") button.setAttribute("aria-busy", "true")
      if (!button.hasAttribute("data-live-busy")) button.setAttribute("data-live-busy", "")
    },

    updated() {
      if (this.pending) this.hold()
    },

    settle() {
      const {button, text} = this.pending
      this.pending = null
      button.removeAttribute("data-live-busy")
      button.removeAttribute("aria-busy")
      button.textContent = text
      button.disabled = this.el.hasAttribute("data-disabled")
    },

    destroyed() {
      this.generation++
      this.pending = null
      this.el.removeEventListener("click", this.onClick)
    },
  }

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

  const registry = window.BilibiUI
  if (!registry) throw new Error("hooks.js needs ui.js loaded first")
  for (const [name, hook] of Object.entries({FactorProof, CodeInput, ColourInput, Combobox, SecretReveal, SecretClear, SecretStored, DisclosureDismiss, MultiSelect, DashboardSort, Fold, LocationAction, StepUpCode})) {
    registry.registerHook(name, hook)
  }
})()

;(() => {
  // Graphic's catalogue reports the actual clipboard result. Never claim a
  // successful copy merely because the tile was clicked.
  class ClipboardCopy {
    mounted() {
      this.onClick = async (event) => {
        const tile = event.target.closest('[data-copy-text]');
        if (!tile || !this.el.contains(tile)) return;
        const text = tile.dataset.copyText;
        let copied = false;
        try { await navigator.clipboard.writeText(text); copied = true; } catch { /* a refusal changes nothing */ }
        // A `copy_button` tile answers for itself: a check named "Copied" for
        // a moment, and nothing at all when the browser refuses. Only the
        // catalogue's tiles report to the server.
        const button = tile.querySelector('[data-copy-button]');
        if (!button) return this.emit(this.el.dataset.copyEvent || 'icon-copied', {text, copied, passive: true});
        if (!copied) return;
        tile.setAttribute('data-copied', '');
        button.setAttribute('aria-label', 'Copied');
        button.setAttribute('title', 'Copied');
        clearTimeout(tile.copyTimer);
        tile.copyTimer = setTimeout(() => {
          tile.removeAttribute('data-copied');
          button.setAttribute('aria-label', button.dataset.copyLabel);
          button.setAttribute('title', button.dataset.copyLabel);
        }, 1500);
      };
      this.el.addEventListener('click', this.onClick);
    }
    destroyed() { this.el.removeEventListener('click', this.onClick); }
  }
  window.BilibiUI.registerHook('ClipboardCopy', ClipboardCopy.prototype);
})();

;(() => {
  // DateInput (the date, date-and-time and time kinds of forms::input, and
  // forms::date_box): one text box that reads and shows the shared formats,
  // "6 Nov 2026", "6 Nov 2026, 14:30" and "14:30", on every browser. A native
  // date or time input draws the browser's own order and clock (mm/dd/yyyy,
  // 02:30 PM on an American system), so it is never the visible box here.
  // The box has no name; its hidden sibling posts what the server always
  // read (yyyy-mm-dd, yyyy-mm-ddTHH:MM or HH:MM), kept in step on every
  // keystroke, so a change, Enter or a submit button carries what the box
  // shows. A date may be typed "6 Nov 2026", "6/11/2026" (day first),
  // "2026-11-06" or "Nov 6 2026"; a time "14:30", "2:30 pm" or "1430". Text
  // it cannot read is posted as typed, so the server's own validation
  // answers it. The icon button opens the browser's picker on a hidden
  // native input (showPicker), which carries min and max.
  const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
  const monthOf = (word) => {
    const key = word.toLowerCase()
    if (key.length < 3) return 0
    return MONTHS.findIndex((month) => key.startsWith(month.toLowerCase())) + 1
  }
  const pad = (n) => String(n).padStart(2, "0")
  // A year typed with two digits is this century's ("26" is 2026); one typed
  // with four is taken as written, so "0000" or "0026" is never moved into
  // this century behind the person's back.
  const yearOf = (digits) => (digits.length === 2 ? 2000 + +digits : +digits)
  // The ISO date, or null when the day does not exist or the year is outside
  // what a date box can hold (0001 to 9999): null posts the text as typed, so
  // the owner refuses it and the field shows its error.
  const isoDate = (y, m, d) => {
    if (y < 1 || y > 9999) return null
    // Date.UTC reads a year below 100 as 19xx; setUTCFullYear does not.
    const date = new Date(0)
    date.setUTCFullYear(y, m - 1, d)
    if (date.getUTCFullYear() !== y || date.getUTCMonth() !== m - 1 || date.getUTCDate() !== d) return null
    return `${String(y).padStart(4, "0")}-${pad(m)}-${pad(d)}`
  }
  const parseDate = (text) => {
    const value = text.trim()
    let match
    if ((match = /^(\d{4})-(\d{1,2})-(\d{1,2})$/.exec(value))) return isoDate(+match[1], +match[2], +match[3])
    if ((match = /^(\d{1,2})[/.\-\s](\d{1,2})[/.\-\s](\d{2}|\d{4})$/.exec(value))) return isoDate(yearOf(match[3]), +match[2], +match[1])
    const words = value.replace(/,/g, " ").split(/[\s/.\-]+/).filter(Boolean)
    if (words.length !== 3 || !/^\d{2}(\d{2})?$/.test(words[2])) return null
    const year = yearOf(words[2])
    if (/^\d{1,2}$/.test(words[0]) && monthOf(words[1])) return isoDate(year, monthOf(words[1]), +words[0])
    if (monthOf(words[0]) && /^\d{1,2}$/.test(words[1])) return isoDate(year, monthOf(words[0]), +words[1])
    return null
  }
  const parseTime = (text) => {
    const match = /^(\d{1,2})(?:[:.h]?(\d{2}))?(?::\d{2})?\s*(?:([ap])\.?m?\.?)?$/i.exec(text.trim())
    if (!match) return null
    let hour = +match[1]
    const minute = match[2] === undefined ? 0 : +match[2]
    const meridiem = match[3]?.toLowerCase()
    if (meridiem) {
      if (hour < 1 || hour > 12) return null
      hour = (hour % 12) + (meridiem === "p" ? 12 : 0)
    }
    if (hour > 23 || minute > 59) return null
    return `${pad(hour)}:${pad(minute)}`
  }
  // The value the server reads for the box's text, or null.
  const parse = (kind, text) => {
    if (kind === "time") return parseTime(text)
    if (kind !== "datetime-local") return parseDate(text)
    const value = text.trim()
    const split = /^(\d{4}-\d{1,2}-\d{1,2})[T\s]+(.+)$/.exec(value) || /^(.*\d{4})[,\s]+(.+)$/.exec(value)
    if (!split) return null
    const date = parseDate(split[1]), time = parseTime(split[2])
    return date && time ? `${date}T${time}` : null
  }
  // The box's text for a posted value, in the shared format.
  const show = (kind, value) => {
    if (!value) return ""
    if (kind === "time") return /^\d{2}:\d{2}/.test(value) ? value.slice(0, 5) : value
    const match = /^(\d{4})-(\d{2})-(\d{2})(?:T(\d{2}:\d{2}))?/.exec(value)
    if (!match) return value
    const date = `${+match[3]} ${MONTHS[+match[2] - 1]} ${match[1]}`
    return kind === "datetime-local" && match[4] ? `${date}, ${match[4]}` : date
  }

  const syncPicker = (picker, parsed) => {
    if (!picker) return
    const inside = parsed && (!picker.min || parsed >= picker.min) && (!picker.max || parsed <= picker.max)
    picker.value = inside ? parsed : ""
  }

  // A date-time box with data-follows="<leader name>" is a filled-in default:
  // each readable leader value sets it data-follows-minutes later on the wall
  // clock. It dispatches no event, so the move is not taken for a hand edit.
  const moveFollowers = (form, leader, start) => {
    if (!form || !leader || !start) return
    for (const box of form.querySelectorAll("[data-follows]")) {
      if (box.dataset.follows !== leader) continue
      const root = box.closest('[data-hook="DateInput"]')
      const hidden = root?.querySelector("input[data-date-value]")
      if (!hidden) continue
      const end = Date.parse(`${start}Z`) + Number(box.dataset.followsMinutes) * 60000
      const moved = new Date(end).toISOString().slice(0, 16)
      hidden.value = moved
      box.value = show("datetime-local", moved)
      syncPicker(root.querySelector("input[data-date-picker]"), moved)
    }
  }

  window.BilibiUI.registerHook("DateInput", {
    mounted() {
      this.kind = () => this.el.dataset.dateKind || "date"
      this.box = () => this.el.querySelector('input[type="text"]')
      this.value = () => this.el.querySelector("input[data-date-value]")
      this.picker = () => this.el.querySelector("input[data-date-picker]")
      // Runs on the wrapper, before live.js reads the form at the document,
      // so the posted value always matches the box.
      this.onInput = (event) => {
        const box = this.box(), value = this.value(), picker = this.picker(), kind = this.kind()
        if (!box || !value) return
        if (event.target !== box && event.target !== picker) return
        const form = this.el.closest("form")
        // Edited by hand, so no longer a default. live.js reads the marker
        // off the event's own control, which may be the picker.
        delete box.dataset.follows
        if (box.dataset.editedMarker) event.target.dataset.editedMarker = box.dataset.editedMarker
        if (event.target === picker) {
          if (!picker.value) return
          value.value = picker.value
          box.value = show(kind, picker.value)
          moveFollowers(form, value.name, picker.value)
          return
        }
        const parsed = parse(kind, box.value)
        value.value = parsed ?? box.value.trim()
        syncPicker(picker, parsed)
        // On leaving the box (change), show what was understood.
        if (event.type === "change" && parsed) box.value = show(kind, parsed)
        moveFollowers(form, value.name, parsed)
      }
      this.onClick = (event) => {
        const button = event.target instanceof Element ? event.target.closest("button") : null
        const picker = this.picker()
        if (!button || button.disabled || !picker) return
        event.preventDefault()
        try {
          picker.showPicker()
        } catch {
          // A browser without showPicker still has the typed box.
          this.box()?.focus()
        }
      }
      // An inline editor opening on a value (or on the first key typed)
      // hands it here, so the box shows it in the shared format.
      this.onValue = (event) => {
        const box = this.box(), value = this.value(), picker = this.picker(), given = event.detail?.value ?? ""
        if (!box || !value) return
        const parsed = parse(this.kind(), given) ?? (/^\d{4}-\d{2}-\d{2}/.test(given) ? given : null)
        value.value = parsed ?? given
        syncPicker(picker, parsed)
        box.value = show(this.kind(), parsed ?? given)
      }
      this.el.addEventListener("input", this.onInput)
      this.el.addEventListener("change", this.onInput)
      this.el.addEventListener("click", this.onClick)
      this.el.addEventListener("bilibi:date-value", this.onValue)
    },
    destroyed() {
      this.el.removeEventListener("input", this.onInput)
      this.el.removeEventListener("change", this.onInput)
      this.el.removeEventListener("click", this.onClick)
      this.el.removeEventListener("bilibi:date-value", this.onValue)
    },
  })
})();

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
          if (!sheet.open) sheet.showModal()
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

// A form switch keeps its boolean in the named hidden input, so normal forms
// and InlineChoice send the same value through their ordinary save contract.
;(() => {
  window.BilibiUI.registerHook('SwitchInput', {
    mounted() {
      this.abort = new AbortController();
      this.el.addEventListener('bilibi:switch-value', () => this.paint(), {signal: this.abort.signal});
      this.el.querySelector('[role="switch"]').addEventListener('click', () => {
        const input = this.el.querySelector('input');
        input.value = input.value === 'true' ? 'false' : 'true';
        this.paint();
        input.dispatchEvent(new Event('change', {bubbles: true}));
      }, {signal: this.abort.signal});
      this.paint();
    },
    updated() { this.paint(); },
    paint() {
      const button = this.el.querySelector('[role="switch"]');
      const on = this.el.querySelector('input').value === 'true';
      button.setAttribute('aria-checked', String(on));
      button.classList.toggle('text-success-ink', on);
      button.classList.toggle('text-ink-muted', !on);
      const track = button.firstElementChild;
      track.classList.toggle('border-success-line', on);
      track.classList.toggle('bg-success-surface', on);
      track.classList.toggle('border-line', !on);
      track.classList.toggle('bg-surface-sunken', !on);
      const thumb = track.firstElementChild;
      thumb.classList.toggle('translate-x-4', on);
      thumb.classList.toggle('bg-success-ink', on);
      thumb.classList.toggle('bg-ink-muted', !on);
      const label = on ? 'On' : 'Off';
      if (button.lastElementChild.textContent !== label) button.lastElementChild.textContent = label;
    },
    destroyed() { this.abort.abort(); },
  });
})();

// Shows a browser notification when an AI app replies in AI Chat while the
// person is not looking at the tab. The notification names the app and never
// carries the reply. Permission is asked only when the person presses the
// button; the control stays hidden when the browser cannot notify or the
// person already answered, so a denial is quiet.
;(() => {
  const supported = () => 'Notification' in window;
  window.BilibiUI.registerHook('ReplyNotifier', {
    mounted() {
      this.abort = new AbortController();
      // The reply already on the page is not news.
      this.seen = this.el.dataset.latestReply || '';
      this.el.addEventListener('click', (event) => {
        if (!event.target.closest('button') || !supported()) return;
        const done = () => this.paint();
        try {
          const asked = Notification.requestPermission(done);
          if (asked && asked.then) asked.then(done, done);
        } catch { done(); }
      }, {signal: this.abort.signal});
      this.paint();
    },
    updated() {
      this.paint();
      const latest = this.el.dataset.latestReply || '';
      if (!latest || latest === this.seen) return;
      this.seen = latest;
      if (!supported() || Notification.permission !== 'granted') return;
      if (document.visibilityState === 'visible' && document.hasFocus()) return;
      try {
        const notice = new Notification(`${this.el.dataset.latestAuthor || 'Your AI'} replied`, {
          body: 'Open Bilibi to read it.',
          tag: 'bilibi-chat-reply',
        });
        notice.onclick = () => { window.focus(); notice.close(); };
      } catch { /* a refused notification changes nothing */ }
    },
    paint() { this.el.hidden = !(supported() && Notification.permission === 'default'); },
    destroyed() { this.abort.abort(); },
  });
})();

// Offers `@handle` autocomplete for the person's own switched-on AI apps in
// the AI Chat composer, plus click-to-insert handle chips.
;(() => {
  window.BilibiUI.registerHook('ChatMention', {
    mounted() {
      this.abort = new AbortController();
      const signal = this.abort.signal;
      this.activeIndex = 0;
      this.matches = [];
      this.triggerStart = -1;
      this.onInput = () => this.refresh();
      this.onKeydown = (event) => this.handleKeydown(event);
      this.onClick = (event) => {
        const chip = event.target.closest('[data-mention-chips] [data-value-key]');
        if (chip) {
          event.preventDefault();
          const handle = chip.getAttribute('data-value-key') || '';
          const mention = handle ? `@${handle}` : '';
          const textarea = this.textarea();
          if (textarea && mention) {
            const val = textarea.value;
            const prefix = val.length === 0 || val.startsWith('@') ? '' : ' ';
            textarea.value = val.startsWith('@')
              ? `${mention} ${val.replace(/^@[a-zA-Z0-9_-]+\s*/, '')}`
              : `${mention}${prefix}${val}`;
            textarea.focus();
            textarea.setSelectionRange(mention.length + 1, mention.length + 1);
            this.hide();
          }
          return;
        }
        const item = event.target.closest('[data-mention-pick]');
        if (item) {
          event.preventDefault();
          const handle = item.getAttribute('data-mention-pick');
          if (handle) this.apply(handle);
        }
      };
      this.el.addEventListener('input', this.onInput, {signal});
      this.el.addEventListener('keyup', this.onInput, {signal});
      this.el.addEventListener('keydown', this.onKeydown, {signal});
      this.el.addEventListener('click', this.onClick, {signal});
      this.syncAria(false);
    },
    updated() {
      this.syncAria(this.matches.length > 0);
    },
    syncAria(expanded) {
      const textarea = this.textarea();
      const menu = this.menu();
      if (!textarea) return;
      textarea.setAttribute('aria-autocomplete', 'list');
      if (menu && menu.id) {
        textarea.setAttribute('aria-controls', menu.id);
      }
      textarea.setAttribute('aria-expanded', expanded ? 'true' : 'false');
      if (expanded && this.matches.length > 0) {
        const prefix = this.el.id || 'chat-mention';
        textarea.setAttribute('aria-activedescendant', `${prefix}-option-${this.activeIndex}`);
      } else {
        textarea.removeAttribute('aria-activedescendant');
      }
    },
    textarea() {
      return this.el.querySelector('textarea');
    },
    menu() {
      return this.el.querySelector('[data-mention-menu]');
    },
    handles() {
      try {
        return JSON.parse(this.el.getAttribute('data-handles') || '[]');
      } catch {
        return [];
      }
    },
    refresh() {
      const textarea = this.textarea();
      if (!textarea) return this.hide();
      const pos = textarea.selectionStart ?? 0;
      const before = textarea.value.slice(0, pos);
      const match = /(^|[^a-zA-Z0-9_.])@([a-zA-Z0-9_-]*)$/.exec(before);
      if (!match) return this.hide();
      const query = match[2].toLowerCase();
      this.triggerStart = pos - match[2].length - 1;
      const all = this.handles();
      this.matches = all.filter((item) =>
        item.handle.toLowerCase().includes(query) || item.label.toLowerCase().includes(query)
      );
      if (this.matches.length === 0) return this.hide();
      if (this.activeIndex >= this.matches.length) this.activeIndex = 0;
      this.render();
    },
    render() {
      const menu = this.menu();
      if (!menu) return;
      menu.replaceChildren();
      const prefix = this.el.id || 'chat-mention';
      this.matches.forEach((item, idx) => {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.id = `${prefix}-option-${idx}`;
        btn.setAttribute('role', 'option');
        btn.setAttribute('aria-selected', idx === this.activeIndex ? 'true' : 'false');
        btn.setAttribute('data-mention-pick', item.handle);
        btn.className = idx === this.activeIndex
          ? 'ui-menu-item flex w-full items-center justify-between gap-2 bg-brand-surface px-3 text-left text-brand-ink'
          : 'ui-menu-item flex w-full items-center justify-between gap-2 px-3 text-left text-ink hover:bg-surface-sunken';
        const left = document.createElement('span');
        left.className = 'font-medium';
        left.textContent = `@${item.handle}`;
        const right = document.createElement('span');
        right.className = 'truncate text-ink-muted';
        right.textContent = item.label;
        btn.append(left, right);
        menu.append(btn);
      });
      menu.classList.remove('hidden');
      this.syncAria(true);
    },
    hide() {
      const menu = this.menu();
      if (menu && !menu.classList.contains('hidden')) {
        menu.classList.add('hidden');
        menu.replaceChildren();
      }
      this.matches = [];
      this.triggerStart = -1;
      this.activeIndex = 0;
      this.syncAria(false);
    },
    apply(handle) {
      const textarea = this.textarea();
      if (!textarea || this.triggerStart < 0) return;
      const pos = textarea.selectionStart ?? textarea.value.length;
      const before = textarea.value.slice(0, this.triggerStart);
      const after = textarea.value.slice(pos);
      const inserted = `@${handle} `;
      textarea.value = `${before}${inserted}${after}`;
      const nextPos = before.length + inserted.length;
      textarea.focus();
      textarea.setSelectionRange(nextPos, nextPos);
      this.hide();
    },
    handleKeydown(event) {
      if (this.matches.length === 0) return;
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        this.activeIndex = (this.activeIndex + 1) % this.matches.length;
        this.render();
      } else if (event.key === 'ArrowUp') {
        event.preventDefault();
        this.activeIndex = (this.activeIndex - 1 + this.matches.length) % this.matches.length;
        this.render();
      } else if (event.key === 'Enter' || event.key === 'Tab') {
        event.preventDefault();
        this.apply(this.matches[this.activeIndex].handle);
      } else if (event.key === 'Escape') {
        event.preventDefault();
        this.hide();
      }
    },
    destroyed() { this.abort.abort(); },
  });

  // Fits axis charts (templates/chart.html) to their container width while
  // keeping 1:1 SVG user units so text-xs (11px) labels never stretch or
  // shrink, scrolling only when categories genuinely need more width than
  // the card holds. Mirrors layout_axis() in apps/base/ui/src/chart_window.rs.
  const CHART_HEIGHT = 240;
  const CHART_BOTTOM = 36;
  const CHART_PLOT_BOTTOM = CHART_HEIGHT - CHART_BOTTOM;
  const CHART_RIGHT = 12;
  const CHART_MAX_WIDTH = 3200;
  const CHART_CHAR_W = 6.6;
  const CHART_LINE_H = 13;
  const CHART_TURN = 40;
  const CHART_COS = Math.cos((CHART_TURN * Math.PI) / 180);
  const CHART_SIN = Math.sin((CHART_TURN * Math.PI) / 180);
  const CHART_LABEL_PAD = 4;
  const CHART_FLAT_GAP = 6;
  const CHART_DATE_FLAT_GAP = 8;
  const CHART_MAX_DATE_CANDIDATES = 32;

  const chartNum = (value) => (Math.round(value * 10) / 10).toFixed(1);

  function chartFitPlot(left, right, width, floor) {
    const cappedFloor = Math.min(floor, Math.max(1, width - 1));
    const spare = Math.max(0, width - cappedFloor);
    const used = left + right;
    if (used <= spare) return [left, right];
    const overflow = used - spare;
    const fromRight = Math.min(overflow, Math.max(0, right));
    return [Math.max(0, left - (overflow - fromRight)), right - fromRight];
  }

  function layoutChartSvg(svg, width, n, baseLeft, each, dateAxis) {
    const labelEls = [...svg.querySelectorAll('[data-chart-label]')];
    const candidates = labelEls.map((el) => ({
      el,
      cat: Number(el.dataset.cat) || 0,
      chars: Number(el.dataset.chars) || 0,
    }));
    const flatY = CHART_HEIGHT - 16;
    const [l0, r0] = chartFitPlot(baseLeft, CHART_RIGHT, width, n * each);
    const band0 = (width - l0 - r0) / n;
    const flatGap = dateAxis ? CHART_DATE_FLAT_GAP : CHART_FLAT_GAP;
    const flatCoords = candidates.map(({cat, chars}) => {
      let x = l0 + (cat + 0.5) * band0;
      const half = (chars * CHART_CHAR_W) / 2;
      if (dateAxis) {
        const minX = CHART_LABEL_PAD + half;
        const maxX = width - CHART_LABEL_PAD - half;
        if (maxX >= minX) x = Math.min(maxX, Math.max(minX, x));
      }
      return {x, half};
    });
    const edgesOk = flatCoords.every(
      ({x, half}) => x - half >= CHART_LABEL_PAD - 0.5 && x + half <= width - CHART_LABEL_PAD + 0.5,
    );
    let gapsOk = true;
    for (let i = 1; i < flatCoords.length; i += 1) {
      if ((flatCoords[i].x - flatCoords[i].half) - (flatCoords[i - 1].x + flatCoords[i - 1].half) < flatGap) {
        gapsOk = false;
        break;
      }
    }

    let left = l0;
    let right = r0;
    let height = CHART_HEIGHT;
    let labelY = flatY;
    let turned = false;
    let positions = [];
    let visible = [];

    if (candidates.length === 0 || (edgesOk && gapsOk)) {
      positions = flatCoords.map(({x}) => x);
      visible = candidates.map(() => true);
    } else if (dateAxis && n > CHART_MAX_DATE_CANDIDATES) {
      positions = flatCoords.map(({x}) => x);
      const m = flatCoords.length;
      visible = new Array(m).fill(false);
      if (m === 1) {
        visible[0] = true;
      } else if (m > 1) {
        const first = flatCoords[0];
        const last = flatCoords[m - 1];
        if (first.x + first.half + CHART_DATE_FLAT_GAP <= last.x - last.half) {
          visible[0] = true;
          let prev = 0;
          for (let k = 1; k < m - 1; k += 1) {
            const cur = flatCoords[k];
            const prevCoord = flatCoords[prev];
            if (cur.x - cur.half >= prevCoord.x + prevCoord.half + CHART_DATE_FLAT_GAP
              && cur.x + cur.half + CHART_DATE_FLAT_GAP <= last.x - last.half) {
              visible[k] = true;
              prev = k;
            }
          }
        }
        visible[m - 1] = true;
      }
    } else {
      turned = true;
      let nextLeft = baseLeft;
      for (const {cat, chars} of candidates) {
        const reach = chars * CHART_CHAR_W * CHART_COS;
        const denom = n - cat - 0.5;
        const need = (n * (reach + CHART_LABEL_PAD) - (cat + 0.5) * (width - CHART_RIGHT)) / denom;
        if (need > nextLeft) nextLeft = need;
      }
      [left, right] = chartFitPlot(nextLeft, CHART_RIGHT, width, n * each);
      const bandTurned = (width - left - right) / n;
      positions = candidates.map(({cat}) => left + (cat + 0.5) * bandTurned);
      const minDx = CHART_LINE_H / CHART_SIN - 0.5;
      const m = positions.length;
      visible = new Array(m).fill(false);
      if (m === 1) {
        visible[0] = true;
      } else if (m > 1) {
        if (dateAxis) {
          if (positions[m - 1] - positions[0] >= minDx) {
            visible[0] = true;
            let prev = positions[0];
            for (let k = 1; k < m - 1; k += 1) {
              if (positions[k] - prev >= minDx && positions[m - 1] - positions[k] >= minDx) {
                visible[k] = true;
                prev = positions[k];
              }
            }
          }
          visible[m - 1] = true;
        } else {
          visible[0] = true;
          let prev = positions[0];
          for (let k = 1; k < m; k += 1) {
            if (positions[k] - prev >= minDx) {
              visible[k] = true;
              prev = positions[k];
            }
          }
        }
      }
      let longest = 0;
      for (let k = 0; k < m; k += 1) {
        if (visible[k] && candidates[k].chars > longest) longest = candidates[k].chars;
      }
      labelY = CHART_PLOT_BOTTOM + 10;
      const rise = longest * CHART_CHAR_W * CHART_SIN + 10;
      height = Math.max(CHART_HEIGHT, labelY + rise + 6);
    }

    const plotW = width - left - right;
    const band = plotW / n;
    const widthText = chartNum(width);
    const heightText = chartNum(height);
    const leftText = chartNum(left);
    const axisXText = chartNum(width - right);
    const tickXText = chartNum(left - 6);
    const labelYText = chartNum(labelY);

    svg.setAttribute('width', widthText);
    svg.setAttribute('height', heightText);
    svg.setAttribute('viewBox', `0 0 ${widthText} ${heightText}`);

    for (const line of svg.querySelectorAll('[data-chart-grid]')) {
      line.setAttribute('x1', leftText);
      line.setAttribute('x2', axisXText);
    }
    for (const tick of svg.querySelectorAll('[data-chart-tick]')) {
      tick.setAttribute('x', tickXText);
    }
    for (let k = 0; k < candidates.length; k += 1) {
      const el = candidates[k].el;
      const xText = chartNum(positions[k]);
      el.setAttribute('x', xText);
      el.setAttribute('y', labelYText);
      if (turned) {
        el.setAttribute('dy', '4');
        el.setAttribute('text-anchor', 'end');
        el.setAttribute('transform', `rotate(-${CHART_TURN} ${xText} ${labelYText})`);
      } else {
        el.removeAttribute('dy');
        el.setAttribute('text-anchor', 'middle');
        el.removeAttribute('transform');
      }
      el.classList.toggle('hidden', !visible[k]);
    }

    const barCoords = svg.dataset.barCoords;
    if (barCoords) {
      const slots = Math.max(1, Number(svg.dataset.barSlots) || 1);
      const inner = band * 0.7;
      const w = Math.max(0.5, inner / slots);
      const wText = chartNum(w);
      const tokens = barCoords.split(' ');
      const rects = svg.querySelectorAll('rect');
      for (let i = 0; i < rects.length && i < tokens.length; i += 1) {
        const [catStr, slotStr] = tokens[i].split(':');
        const x = left + Number(catStr) * band + (band - inner) / 2 + Number(slotStr) * w;
        rects[i].setAttribute('x', chartNum(x));
        rects[i].setAttribute('width', wText);
      }
    }

    for (const poly of svg.querySelectorAll('[data-chart-line]')) {
      const raw = poly.dataset.chartLine;
      if (!raw) continue;
      const points = raw.split(' ').map((pair) => {
        const [catStr, yStr] = pair.split(':');
        return `${chartNum(left + (Number(catStr) + 0.5) * band)},${yStr}`;
      }).join(' ');
      poly.setAttribute('points', points);
    }
    for (const dot of svg.querySelectorAll('[data-chart-dot]')) {
      dot.setAttribute('cx', chartNum(left + (Number(dot.dataset.chartDot) + 0.5) * band));
    }
  }

  window.BilibiUI.registerHook('ChartFit', {
    mounted() {
      this.lastWidth = 0;
      this.lastSig = '';
      this.fit = (force = false) => {
        const svg = this.el.querySelector('svg[data-categories]');
        if (!svg) return;
        const available = Math.floor(this.el.clientWidth);
        if (available <= 0) return;
        const n = Number(svg.dataset.categories);
        const baseLeft = Number(svg.dataset.baseLeft);
        const minWidth = Number(svg.dataset.minWidth);
        const each = Number(svg.dataset.pitch);
        if (!(n > 0) || !Number.isFinite(baseLeft) || !Number.isFinite(minWidth) || !(each > 0)) return;
        const dateAxis = svg.dataset.dateAxis === 'true';
        const width = Math.min(CHART_MAX_WIDTH, Math.max(minWidth, available));
        const sig = `${n}:${baseLeft}:${minWidth}:${each}:${dateAxis}`;
        if (!force && this.lastWidth === width && this.lastSig === sig) return;
        this.lastWidth = width;
        this.lastSig = sig;
        layoutChartSvg(svg, width, n, baseLeft, each, dateAxis);
      };
      this.resize = new ResizeObserver(() => this.fit(false));
      this.resize.observe(this.el);
      this.fit(true);
    },
    updated() {
      this.fit(true);
    },
    destroyed() {
      this.resize?.disconnect();
    },
  });
})();
