// The combobox of templates/forms.html (Combobox).
;(() => {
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

      // A combobox may borrow its option rows from one shared OptionList on
      // the page (data-options-from). The rows stay in that hidden list until
      // this list opens, then copy in with this control's ids and leave again
      // when it closes so a live update to the shared list reaches the next open.
      this.optionsSource = () => {
        const id = this.el.dataset.optionsFrom
        if (!id) return null
        const source = document.getElementById(id)
        return source?.content || source || null
      }

      this.sourceOptions = () => Array.from(this.optionsSource()?.querySelectorAll('[role="option"]') || [])

      this.allOptions = () => {
        const local = this.options()
        if (local.some(option => !option.hasAttribute("data-create"))) return local
        const source = this.sourceOptions()
        return source.length ? source : local
      }

      this.materialize = () => {
        const source = this.optionsSource()
        if (!source || !this.listbox) return false
        if (this.options().some(option => !option.hasAttribute("data-create"))) return false
        const from = this.el.dataset.optionsFrom || ""
        const to = this.input?.id || this.listbox.id
        const remap = id => (from && id?.startsWith(from) ? to + id.slice(from.length) : id)
        const nodes = Array.from(source.children).map(node => {
          const clone = node.cloneNode(true)
          clone.setAttribute("data-shared-options", "")
          const elements = [clone, ...clone.querySelectorAll("[id], [aria-describedby]")]
          for (const el of elements) {
            if (el.id) el.id = remap(el.id)
            if (el.hasAttribute("aria-describedby")) {
              const ids = el.getAttribute("aria-describedby").split(/\s+/).filter(Boolean).map(remap)
              el.setAttribute("aria-describedby", ids.join(" "))
            }
          }
          return clone
        })
        let anchor = this.noMatches
        for (const node of nodes) {
          if (anchor) { anchor.after(node); anchor = node }
          else this.listbox.appendChild(node)
        }
        if (nodes.length) this.bindOptions()
        return nodes.length > 0
      }

      this.clearSharedOptions = () => {
        if (!this.el.dataset.optionsFrom || !this.listbox) return
        for (const node of [...this.listbox.querySelectorAll("[data-shared-options]")]) node.remove()
      }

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
          this.clearSharedOptions()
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

        this.materialize()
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
        const selected = this.allOptions().find(option => option.dataset.value === this.selectedValue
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
        this.materialize()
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
      else {
        this.materialize()
        this.setEditing(this.editing)
      }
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

  window.BilibiUI.registerHook("Combobox", Combobox)
})()
