// The browser half of the flexible table (templates/flex_table.html,
// data-hook="FlexTable").
// The server renders the whole table; this hook owns only what a browser can
// do, and reports every intent as the table's one event with an `op` through
// `this.emit` (the transport's queued `bilibi:event`):
//
//   * Dragging a chip or a heading onto another reorders the columns (`move`).
//   * The zoom controls carry data-zoom-op and no data-event, so each press is
//     raised here as its own intent and the transport queues it: three presses
//     on "Taller rows" are three steps, and Normal straight after Compact lands.
//     Nothing is dropped while an earlier reply is in flight.
//   * The bar widths: the host CSP refuses a style attribute, and the patcher
//     removes the style it did not render, so data-bar is written through the
//     CSSOM after every patch, and only where it differs.
//   * Choosing a lens closes its menu at once.
//
// The notch's aria-expanded is the one record of open (DisclosureDismiss owns
// it; the notch is data-live-ignore), so nothing here tracks open state.
(() => {
  const FlexTable = {
    mounted() {
      // The card layout follows the list's own width, so a narrow tile on a
      // wide screen matches a phone. A zero width is not laid out yet.
      this.widths = new ResizeObserver(() => this.orderColumns())
      this.widths.observe(this.el)
      this.onLocation = () => this.applyReturnAddress()
      window.addEventListener('bilibi:location', this.onLocation)
      this.drag = null

      this.onDragStart = (event) => this.dragStart(event)
      this.onDragOver = (event) => this.dragOver(event)
      this.onDragLeave = (event) => this.dragLeave(event)
      this.onDrop = (event) => this.drop(event)
      this.onDragEnd = () => this.dragEnd()
      this.onClick = (event) => this.press(event)
      this.onChange = (event) => this.change(event)
      this.onDialogClose = () => this.saveOpenButton()?.focus({preventScroll: true})
      this.boundDialog = null
      this.lastSavedSeq = this.saveDialog()?.dataset.savedSeq ?? null

      this.el.addEventListener('dragstart', this.onDragStart)
      this.el.addEventListener('dragover', this.onDragOver)
      this.el.addEventListener('dragleave', this.onDragLeave)
      this.el.addEventListener('drop', this.onDrop)
      this.el.addEventListener('dragend', this.onDragEnd)
      this.el.addEventListener('click', this.onClick)
      this.el.addEventListener('change', this.onChange)

      this.bindSaveDialog()
      this.syncSaveViewAudience(false)
      this.orderColumns()
      this.applyBars()
      this.applyReturnAddress()
    },

    updated() {
      this.bindSaveDialog()
      const dialog = this.saveDialog()
      if (dialog) {
        const seq = dialog.dataset.savedSeq ?? null
        if (this.lastSavedSeq !== null && seq !== this.lastSavedSeq) {
          this.lastSavedSeq = seq
          if (dialog.open) dialog.close()
        } else if (this.lastSavedSeq === null) {
          this.lastSavedSeq = seq
        }
        this.syncSaveViewAudience(false)
      }
      this.orderColumns()
      this.applyBars()
      this.applyReturnAddress()
    },

    destroyed() {
      this.widths.disconnect()
      window.removeEventListener('bilibi:location', this.onLocation)
      if (this.boundDialog) this.boundDialog.removeEventListener('close', this.onDialogClose)
      this.el.removeEventListener('dragstart', this.onDragStart)
      this.el.removeEventListener('dragover', this.onDragOver)
      this.el.removeEventListener('dragleave', this.onDragLeave)
      this.el.removeEventListener('drop', this.onDrop)
      this.el.removeEventListener('dragend', this.onDragEnd)
      this.el.removeEventListener('click', this.onClick)
      this.el.removeEventListener('change', this.onChange)
    },

    // --- save view modal -------------------------------------------------

    saveDialog() {
      return this.el.querySelector(':scope > [data-save-view-dialog]')
    },

    saveOpenButton() {
      return document.getElementById(`${this.el.id}-save-view-open`)
    },

    bindSaveDialog() {
      const dialog = this.saveDialog()
      if (this.boundDialog === dialog) return
      if (this.boundDialog) this.boundDialog.removeEventListener('close', this.onDialogClose)
      this.boundDialog = dialog
      if (dialog) dialog.addEventListener('close', this.onDialogClose)
    },

    syncSaveViewAudience(focusRole = false) {
      const dialog = this.saveDialog()
      if (!dialog) return
      const roleWrap = dialog.querySelector('[data-save-view-role]')
      if (!roleWrap) return
      const checked = dialog.querySelector('input[name="audience"]:checked')
      const showRole = checked?.value === 'role'
      if (roleWrap.hidden !== !showRole) roleWrap.hidden = !showRole
      if (showRole && focusRole) {
        roleWrap.querySelector('[role="combobox"]')?.focus({preventScroll: true})
      }
    },

    resetSaveViewDialog() {
      const dialog = this.saveDialog()
      if (!dialog) return
      const nameInput = dialog.querySelector('input[name="name"]')
      if (nameInput) nameInput.value = ''
      const onlyMe = dialog.querySelector('input[name="audience"][value="only_me"]')
      if (onlyMe) onlyMe.checked = true
      const roleHidden = dialog.querySelector('input[name="role_id"]')
      if (roleHidden) roleHidden.value = ''
      const roleCombo = dialog.querySelector('[data-save-view-role] [role="combobox"]')
      if (roleCombo) roleCombo.value = ''
      const error = dialog.querySelector('[data-save-view-error]')
      if (error) {
        error.classList.add('hidden')
        const text = error.querySelector('[data-save-view-error-text]')
        if (text) text.textContent = ''
      }
      this.syncSaveViewAudience(false)
    },

    openSaveView() {
      const dialog = this.saveDialog()
      if (!dialog || dialog.open) return
      this.resetSaveViewDialog()
      dialog.showModal()
      dialog.querySelector('input[name="name"]')?.focus({preventScroll: true})
    },

    closeSaveView() {
      const dialog = this.saveDialog()
      if (!dialog || !dialog.open) return
      dialog.close()
    },

    change(event) {
      const target = event.target
      if (target instanceof HTMLInputElement && target.name === 'audience' && target.closest('[data-save-view-dialog]')) {
        this.syncSaveViewAudience(target.value === 'role')
      }
    },

    applyReturnAddress() {
      const grid = new URL(location.href)
      if (grid.searchParams.has('return_to')) grid.searchParams.delete('return_to')
      const controls = 'a[data-record-link][href], button[data-record-select][data-path]'
      const source = grid.pathname + grid.search
      for (const control of this.el.querySelectorAll(`tbody td :is(${controls})`)) {
        if (control.closest('[data-table-frame]') !== this.el) continue
        const attribute = control.matches('a') ? 'href' : 'data-path'
        const path = control.getAttribute(attribute)
        const target = URL.parse(path, location.href)
        if (!target || target.origin !== location.origin || target.pathname === location.pathname || target.pathname.startsWith('//')) continue
        target.searchParams.set('return_to', source)
        const address = target.pathname + target.search + target.hash
        if (address !== path) control.setAttribute(attribute, address)
      }
    },

    // Move the actual cells so reading order on a phone is name, status, then
    // the key fields. Column indices restore the server's arrangement once the
    // list is wide enough for the table.
    orderColumns() {
      const phone = this.el.clientWidth > 0 && this.el.clientWidth < 640
      for (const row of this.el.querySelectorAll('[data-viewport] > table > thead > tr, [data-viewport] > table > tbody > tr')) {
        const cells = Array.from(row.children).filter(cell => cell.hasAttribute('data-column-index'))
        if (!cells.length) continue
        const end = cells[cells.length - 1].nextSibling
        const original = [...cells]
        cells.sort((a, b) => (phone ? Number(a.dataset.phoneRank) - Number(b.dataset.phoneRank) : 0) || Number(a.dataset.columnIndex) - Number(b.dataset.columnIndex))
        if (cells.every((cell, index) => cell === original[index])) continue
        const active = document.activeElement
        const focused = cells.some(cell => cell.contains(active))
        const scroll = []
        const start = focused ? active.selectionStart : null
        const finish = focused ? active.selectionEnd : null
        const direction = focused ? active.selectionDirection : null
        const selection = focused && active.isContentEditable ? window.getSelection() : null
        const range = selection?.rangeCount ? {
          anchor: selection.anchorNode, anchorOffset: selection.anchorOffset,
          focus: selection.focusNode, focusOffset: selection.focusOffset,
        } : null
        if (focused) {
          for (let el = active; el; el = el.parentElement) {
            scroll.push({el, top: el.scrollTop, left: el.scrollLeft})
          }
        }
        for (const cell of cells) row.insertBefore(cell, end)
        if (focused && active.isConnected) {
          active.focus({preventScroll: true})
          if (typeof start === 'number') active.setSelectionRange(start, finish, direction)
          if (range) selection.setBaseAndExtent(range.anchor, range.anchorOffset, range.focus, range.focusOffset)
          for (const {el, top, left} of scroll) {
            if (el.scrollTop !== top) el.scrollTop = top
            if (el.scrollLeft !== left) el.scrollLeft = left
          }
        }
      }
    },

    push(payload) {
      this.emit(this.el.dataset.event, payload)
    },

    // --- zoom and lens ---------------------------------------------------

    // A step carries its direction and a preset its name, as data attributes
    // the server rendered. A disabled step is the end of the range.
    press(event) {
      if (event.target.closest('[data-save-view-open]')) {
        this.openSaveView()
        return
      }
      const button = event.target.closest('button')
      if (event.target.closest('[data-role="save-view-cancel"], [data-save-view-cancel]') || button?.id === `${this.el.id}-save-view-cancel`) {
        this.closeSaveView()
        return
      }
      const control = event.target.closest('[data-zoom-op]')
      if (control && !control.disabled) {
        const {zoomOp: op, dir, preset} = control.dataset
        this.push({op, ...(dir && {dir}), ...(preset && {preset})})
        return
      }
      // The transport sends the lens itself (data-event); its menu closes now.
      const lens = event.target.closest('[data-op="lens"]')
      const trigger = lens && lens.closest('[data-hook="DisclosureDismiss"]')?.querySelector('[aria-expanded]')
      if (trigger && trigger.getAttribute('aria-expanded') !== 'false') trigger.setAttribute('aria-expanded', 'false')
    },

    // --- bars (CSSOM, because the CSP refuses inline style) ---------------

    applyBars() {
      for (const bar of this.el.querySelectorAll('[data-bar]')) {
        const percent = parseFloat(bar.dataset.bar)
        const width = Number.isFinite(percent) ? `${percent}%` : '0%'
        if (bar.style.width !== width) bar.style.width = width
      }
    },

    // --- drag to reorder ---------------------------------------------------

    dragStart(event) {
      const source = event.target.closest('[data-chip], [data-header]')
      if (!source) return
      this.drag = {spec: source.dataset.chip || source.dataset.header}
      source.dataset.dragging = 'true'
      event.dataTransfer.effectAllowed = 'move'
      event.dataTransfer.setData('text/plain', this.drag.spec)
    },

    dragOver(event) {
      if (!this.drag) return
      const over = event.target.closest('[data-chip], [data-header]')
      if (!over) return
      event.preventDefault()
      event.dataTransfer.dropEffect = 'move'
      this.clearDropMarks()
      const spec = over.dataset.chip || over.dataset.header
      if (spec !== this.drag.spec) over.dataset.drop = this.before(event, over) ? 'before' : 'after'
    },

    dragLeave(event) {
      const left = event.target.closest && event.target.closest('[data-chip], [data-header]')
      if (left) delete left.dataset.drop
    },

    drop(event) {
      if (!this.drag) return
      event.preventDefault()
      const over = event.target.closest('[data-chip], [data-header]')
      const spec = this.drag.spec
      if (over) {
        const target = over.dataset.chip || over.dataset.header
        if (target !== spec) {
          const before = this.before(event, over)
          this.push({op: 'move', spec, before: before ? target : this.after(target)})
        }
      }
      this.dragEnd()
    },

    // The spec following `target` in the current order, or null at the end.
    // The chips are the order: the server renders one per column.
    after(target) {
      const specs = [...this.el.querySelectorAll('[data-chip]')].map((chip) => chip.dataset.chip)
      const index = specs.indexOf(target)
      return index >= 0 && index + 1 < specs.length ? specs[index + 1] : null
    },

    before(event, element) {
      const box = element.getBoundingClientRect()
      return event.clientX < box.left + box.width / 2
    },

    dragEnd() {
      this.clearDropMarks()
      for (const el of this.el.querySelectorAll('[data-dragging]')) delete el.dataset.dragging
      this.drag = null
    },

    clearDropMarks() {
      for (const el of this.el.querySelectorAll('[data-drop]')) delete el.dataset.drop
    },
  }

  // A live patch replaces the scoped choices, while the browser owns the
  // query, current branch and highlight. Only a selection goes to the server.
  const ColumnPicker = {
    mounted() {
      this.input = this.el.querySelector('input')
      this.panel = this.el.querySelector('.floating-list')
      this.list = this.el.querySelector('[role=listbox]')
      this.back = this.el.querySelector('[data-back]')
      this.status = this.el.querySelector('[role=status]')
      this.template = this.el.querySelector('template')
      this.input.onfocus = () => {
        if (this.panel.hidden) this.open()
      }
      this.input.onclick = () => {
        this.input.focus({preventScroll: true})
        if (this.panel.hidden) this.open()
      }
      this.input.oninput = () => this.open()
      this.back.onclick = () => this.browse(this.branch.parent)
      this.jump = this.el.querySelector('[data-links]')
      this.jump.onclick = () => {
        this.input.focus({preventScroll: true})
        this.highlight(this.branch.fields.length)
        this.list.querySelector('[role=presentation]').scrollIntoView({block: 'start', container: 'nearest'})
      }
      this.el.querySelector('[data-close]').onclick = () => this.close(true)
      this.el.onkeydown = event => this.key(event)
      this.el.addEventListener('focusout', event => {
        if (!this.el.contains(event.relatedTarget)) this.close()
      })
      // Keep focus on the combobox when selecting or scrolling with a mouse.
      this.panel.onmousedown = event => event.preventDefault()
      this.outside = event => {
        if (!this.el.contains(event.target)) this.close()
      }
    },

    updated() {
      if (this.source !== this.el.dataset.choices) {
        this.source = null
        if (!this.panel.hidden) this.open()
      }
    },

    destroyed() {
      document.removeEventListener('click', this.outside, true)
    },

    open() {
      if (!this.source) {
        this.source = this.el.dataset.choices
        this.root = {links: new Map(), fields: [], path: []}
        this.branch = this.root
        this.fields = JSON.parse(this.source).map(([spec, label]) => {
          // Group by link key, never by a possibly repeated display name.
          // A count ends at its link. Other paths end in a field.
          const keys = spec.split(':')[0].split('.')
          if (!spec.endsWith(':count')) keys.pop()
          const words = label.split(' › ')
          let node = this.root
          for (const key of keys) {
            if (words.length < 2) break
            const name = words.shift()
            if (!node.links.has(key)) {
              node.links.set(key, {name, parent: node, links: new Map(), fields: [], path: [...node.path, name], count: 0})
            }
            node = node.links.get(key)
            node.count++
          }
          const field = {spec, label, depth: node.path.length, name: words.join(' › '), search: (label + ' ' + spec).toLowerCase()}
          node.fields.push(field)
          return field
        })
      }
      document.addEventListener('click', this.outside, true)
      this.panel.hidden = false
      this.input.setAttribute('aria-expanded', 'true')
      this.render()
    },

    close(restore = false) {
      if (this.panel.hidden) return
      if (restore) this.input.focus({preventScroll: true})
      this.panel.hidden = true
      this.input.value = ''
      this.input.setAttribute('aria-expanded', 'false')
      this.input.removeAttribute('aria-activedescendant')
      this.branch = this.root
      this.list.replaceChildren()
      document.removeEventListener('click', this.outside, true)
    },

    browse(node) {
      this.input.focus({preventScroll: true})
      this.branch = node
      this.render()
    },

    render(limit = 50) {
      const query = this.input.value.trim().toLowerCase()
      const tokens = query.split(/[\s.:›>]+/).filter(Boolean)
      const searching = tokens.length > 0
      const {links, fields, path} = this.branch
      this.back.hidden = searching || !path.length
      this.options = []
      this.active = -1
      this.input.removeAttribute('aria-activedescendant')
      const rows = document.createDocumentFragment()
      const option = (name, detail, action, title) => {
        const row = this.template.content.firstElementChild.cloneNode(true)
        // Keep DOM focus on the input while exposing each active descendant
        // to assistive technology without adding a tab stop per option.
        row.tabIndex = -1
        row.id = this.list.id + '-' + this.options.length
        row.firstElementChild.textContent = name
        row.lastElementChild.textContent = detail
        if (title) row.title = title
        row.onclick = action
        this.options.push(row)
        rows.append(row)
      }
      const add = field => option(searching ? field.label : field.name, '+', () => {
        this.close(true)
        const bar = this.el.closest('[data-table-customize]')
        this.emit(this.el.dataset.gridEvent, {
          op: 'add', spec: field.spec,
          onReply: () => {
            // The last choice removes the focused input. Leave a person who
            // has already tabbed elsewhere where they are.
            if (!this.el.isConnected && document.activeElement === document.body) {
              bar.querySelector('button[aria-expanded]')?.focus({preventScroll: true})
            }
          },
        })
      }, field.spec)
      if (searching) {
        const matches = this.fields.filter(field => tokens.every(token => field.search.includes(token)))
        // A pasted path wins. For the same field on several records,
        // prefer the nearest record over the catalog's traversal order.
        const rank = field => field.spec === query ? 0 : field.name.toLowerCase() === query ? 1 : 2
        matches.sort((a, b) => rank(a) - rank(b) || a.depth - b.depth)
        this.status.textContent = matches.length ? matches.length + (matches.length === 1 ? ' match' : ' matches') : 'No matching columns'
        matches.slice(0, limit).forEach(add)
        if (matches.length > limit) option('Show more', '', () => {
          this.render(limit + 50)
          this.highlight(limit)
        })
      } else {
        this.status.textContent = path.length ? path.join(' › ') : fields.length ? 'This record' : 'Linked records'
        fields.forEach(add)
        if (links.size && fields.length) {
          const heading = document.createElement('div')
          heading.className = 'px-2 pb-1 pt-2 text-xs text-ink-muted'
          heading.setAttribute('role', 'presentation')
          heading.textContent = 'Linked records'
          rows.append(heading)
        }
        for (const child of links.values()) {
          const count = child.count + (child.count === 1 ? ' column' : ' columns')
          option(child.name, child.count + '  ›', () => this.browse(child), 'Browse ' + count)
        }
      }
      this.list.replaceChildren(rows)
      this.list.scrollTop = 0
      this.jump.hidden = searching || !links.size || !fields.length ||
        this.options[fields.length].getBoundingClientRect().bottom <= this.list.getBoundingClientRect().bottom
      if (searching && this.options.length) this.highlight(0)
    },

    highlight(index) {
      this.options[this.active]?.setAttribute('aria-selected', 'false')
      this.active = index
      const row = this.options[index]
      row.setAttribute('aria-selected', 'true')
      this.input.setAttribute('aria-activedescendant', row.id)
      row.scrollIntoView({block: 'nearest', container: 'nearest'})
    },

    key(event) {
      if (event.isComposing) return
      if (event.key === 'Escape' && !this.panel.hidden) {
        event.preventDefault()
        event.stopPropagation()
        this.close(true)
      } else if (event.target === this.input) {
        if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
          event.preventDefault()
          if (this.panel.hidden) this.open()
          const length = this.options.length
          const next = event.key === 'ArrowDown' ? this.active + 1 : this.active <= 0 ? length - 1 : this.active - 1
          if (length) this.highlight(next % length)
        } else if (event.key === 'Enter') {
          event.preventDefault()
          if (this.panel.hidden) this.open()
          else this.options[this.active]?.click()
        } else if (event.key === 'Backspace' && !this.input.value && this.branch.parent) {
          event.preventDefault()
          this.browse(this.branch.parent)
        }
      }
    },
  }

  window.BilibiUI.registerHook('FlexTable', FlexTable)
  window.BilibiUI.registerHook('ColumnPicker', ColumnPicker)
})()
