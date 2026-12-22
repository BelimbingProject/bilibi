// The browser half of the flexible table (templates/flex_table.html,
// data-hook="FlexTable").
// The server renders the whole table; this hook owns only what a browser can
// do, and reports every intent as the table's one event with an `op` through
// `this.emit` (the transport's queued `bilibi:event`):
//
//   * Dragging a column of the tab or a heading onto another reorders the
//     columns (`move`). HTML drag and drop answers a mouse only, so a finger
//     held on a column of the tab picks it up (TOUCH_HOLD).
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
  // Milliseconds a finger rests on a column before it lifts, and the pixels it
  // may drift meanwhile: anything else is a scroll.
  const TOUCH_HOLD = 300
  const TOUCH_SLOP = 8

  const FlexTable = {
    mounted() {
      // The card layout follows the list's own width, so a narrow tile on a
      // wide screen matches a phone. A zero width is not laid out yet.
      this.widths = new ResizeObserver(() => {
        this.orderColumns()
        this.syncScroll()
      })
      this.widths.observe(this.el)
      this.viewport = null
      this.onScroll = () => this.syncScroll()
      this.onLocation = () => this.applyReturnAddress()
      window.addEventListener('bilibi:location', this.onLocation)
      this.drag = null
      this.held = null

      this.onDragStart = (event) => this.dragStart(event)
      this.onDragOver = (event) => this.dragOver(event)
      this.onDragLeave = (event) => this.dragLeave(event)
      this.onDrop = (event) => this.drop(event)
      this.onDragEnd = () => this.dragEnd()
      this.onClick = (event) => this.press(event)
      this.onChange = (event) => this.change(event)
      this.onTouchStart = (event) => this.touchStart(event)
      this.onTouchMove = (event) => this.touchMove(event)
      this.onTouchEnd = (event) => this.touchEnd(event)
      this.onTouchCancel = () => this.touchStop()
      this.onContextMenu = (event) => {
        if (this.held) event.preventDefault()
      }
      this.savedSeq = this.saveForm()?.dataset.savedSeq

      this.el.addEventListener('dragstart', this.onDragStart)
      this.el.addEventListener('dragover', this.onDragOver)
      this.el.addEventListener('dragleave', this.onDragLeave)
      this.el.addEventListener('drop', this.onDrop)
      this.el.addEventListener('dragend', this.onDragEnd)
      this.el.addEventListener('click', this.onClick)
      this.el.addEventListener('change', this.onChange)
      this.el.addEventListener('touchstart', this.onTouchStart, {passive: true})
      this.el.addEventListener('touchmove', this.onTouchMove, {passive: false})
      this.el.addEventListener('touchend', this.onTouchEnd)
      this.el.addEventListener('touchcancel', this.onTouchCancel)
      this.el.addEventListener('contextmenu', this.onContextMenu)

      this.syncAudience()
      this.orderColumns()
      this.syncScroll()
      this.applyBars()
      this.applyReturnAddress()
      document.fonts?.ready?.then(() => {
        if (this.el.isConnected) this.syncScroll()
      })
    },

    updated() {
      const seq = this.saveForm()?.dataset.savedSeq
      if (seq !== this.savedSeq) this.clearSaveForm()
      this.savedSeq = seq
      this.syncAudience()
      this.orderColumns()
      this.syncScroll()
      this.applyBars()
      this.applyReturnAddress()
    },

    destroyed() {
      this.widths.disconnect()
      this.viewport?.removeEventListener('scroll', this.onScroll)
      this.viewport = null
      window.removeEventListener('bilibi:location', this.onLocation)
      this.touchStop()
      this.el.removeEventListener('dragstart', this.onDragStart)
      this.el.removeEventListener('dragover', this.onDragOver)
      this.el.removeEventListener('dragleave', this.onDragLeave)
      this.el.removeEventListener('drop', this.onDrop)
      this.el.removeEventListener('dragend', this.onDragEnd)
      this.el.removeEventListener('click', this.onClick)
      this.el.removeEventListener('change', this.onChange)
      this.el.removeEventListener('touchstart', this.onTouchStart)
      this.el.removeEventListener('touchmove', this.onTouchMove)
      this.el.removeEventListener('touchend', this.onTouchEnd)
      this.el.removeEventListener('touchcancel', this.onTouchCancel)
      this.el.removeEventListener('contextmenu', this.onContextMenu)
    },

    // --- save view ---------------------------------------------------------

    saveForm() {
      return this.el.querySelector(':scope > [data-table-customize] [data-save-view]')
    },

    // The role picker belongs to "Specific role" only.
    syncAudience(focus = false) {
      const form = this.saveForm()
      const role = form?.querySelector('[data-save-view-role]')
      if (!role) return
      const asked = form.querySelector('input[name="audience"]:checked')?.value === 'role'
      if (role.hidden === asked) role.hidden = !asked
      if (asked && focus) role.querySelector('[role="combobox"]')?.focus({preventScroll: true})
    },

    // A saved view leaves the form as the page first drew it.
    clearSaveForm() {
      const form = this.saveForm()
      const onlyMe = form?.querySelector('input[name="audience"][value="only_me"]')
      if (onlyMe) onlyMe.checked = true
      for (const input of form?.querySelectorAll('[data-save-view-role] input') ?? []) input.value = ''
    },

    change(event) {
      const target = event.target
      if (target.name === 'audience' && target.closest('[data-save-view]')) this.syncAudience(target.value === 'role')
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
      for (const row of this.el.querySelectorAll('[data-viewport] > table > thead > tr, [data-viewport] > table > tbody > tr, [data-viewport] > table > tfoot > tr')) {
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

    // Report horizontal scroll room on `[data-viewport]` so wide phone tables
    // show their right-edge swipe cue and frozen-column shadow without inline styles.
    syncScroll() {
      const viewport = this.el.querySelector(':scope > [data-viewport]')
      if (!viewport) return
      if (!this.el.hasAttribute('data-phone-table')) {
        if (this.viewport) {
          this.viewport.removeEventListener('scroll', this.onScroll)
          this.viewport = null
        }
        this.setFlag(viewport, 'scrollableX', false)
        this.setFlag(viewport, 'scrollLeft', false)
        this.setFlag(viewport, 'scrollRight', false)
        return
      }
      if (this.viewport !== viewport) {
        this.viewport?.removeEventListener('scroll', this.onScroll)
        this.viewport = viewport
        this.viewport.addEventListener('scroll', this.onScroll, {passive: true})
      }
      const max = viewport.scrollWidth - viewport.clientWidth
      const scrollable = max > 2
      this.setFlag(viewport, 'scrollableX', scrollable)
      this.setFlag(viewport, 'scrollLeft', scrollable && viewport.scrollLeft > 2)
      this.setFlag(viewport, 'scrollRight', scrollable && viewport.scrollLeft < max - 2)
    },

    setFlag(el, key, on) {
      if (on) {
        if (el.dataset[key] !== 'true') el.dataset[key] = 'true'
      } else if (key in el.dataset) {
        delete el.dataset[key]
      }
    },

    push(payload) {
      this.emit(this.el.dataset.event, payload)
    },

    // --- zoom and lens ---------------------------------------------------

    // A step carries its direction and a preset its name, as data attributes
    // the server rendered. A disabled step is the end of the range.
    press(event) {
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
      this.lift(source)
      event.dataTransfer.effectAllowed = 'move'
      event.dataTransfer.setData('text/plain', this.drag.spec)
    },

    dragOver(event) {
      if (!this.drag) return
      const over = event.target.closest('[data-chip], [data-header]')
      if (!over) return
      event.preventDefault()
      event.dataTransfer.dropEffect = 'move'
      this.mark(event, over)
    },

    dragLeave(event) {
      const left = event.target.closest && event.target.closest('[data-chip], [data-header]')
      if (left) delete left.dataset.drop
    },

    drop(event) {
      if (!this.drag) return
      event.preventDefault()
      this.land(event, event.target.closest('[data-chip], [data-header]'))
    },

    lift(source) {
      this.drag = {spec: source.dataset.chip || source.dataset.header}
      source.dataset.dragging = 'true'
    },

    mark(point, over) {
      this.clearDropMarks()
      const spec = over.dataset.chip || over.dataset.header
      if (spec !== this.drag.spec) over.dataset.drop = this.before(point, over) ? 'before' : 'after'
    },

    land(point, over) {
      const spec = this.drag.spec
      const target = over && (over.dataset.chip || over.dataset.header)
      if (target && target !== spec) {
        this.push({op: 'move', spec, before: this.before(point, over) ? target : this.after(target)})
      }
      this.dragEnd()
    },

    // The spec following `target` in the tab, hidden columns included, or null
    // at the end.
    after(target) {
      const specs = [...this.el.querySelectorAll('[data-chip]')].map((chip) => chip.dataset.chip)
      const index = specs.indexOf(target)
      return index >= 0 && index + 1 < specs.length ? specs[index + 1] : null
    },

    // The tab's columns run down, the headings across.
    before(point, element) {
      const box = element.getBoundingClientRect()
      return element.dataset.chip === undefined
        ? point.clientX < box.left + box.width / 2
        : point.clientY < box.top + box.height / 2
    },

    dragEnd() {
      this.clearDropMarks()
      for (const el of this.el.querySelectorAll('[data-dragging]')) delete el.dataset.dragging
      this.drag = null
    },

    clearDropMarks() {
      for (const el of this.el.querySelectorAll('[data-drop]')) delete el.dataset.drop
    },

    // --- the same by touch --------------------------------------------------

    touchStart(event) {
      this.touchStop()
      const chip = event.target.closest('[data-chip]')
      if (!chip || event.touches.length > 1 || event.target.closest('button')) return
      const {clientX, clientY} = event.touches[0]
      // The browser's own long-press drag would take the finger away.
      chip.draggable = false
      this.held = {chip, clientX, clientY, timer: setTimeout(() => this.lift(chip), TOUCH_HOLD)}
    },

    touchMove(event) {
      if (!this.held) return
      const point = event.touches[0]
      if (!this.drag) {
        const drift = Math.hypot(point.clientX - this.held.clientX, point.clientY - this.held.clientY)
        if (drift > TOUCH_SLOP) this.touchStop()
        return
      }
      event.preventDefault()
      const list = this.held.chip.parentElement
      const box = list.getBoundingClientRect()
      if (point.clientY < box.top + 24) list.scrollTop -= 8
      else if (point.clientY > box.bottom - 24) list.scrollTop += 8
      const over = this.chipAt(point)
      if (over) this.mark(point, over)
      else this.clearDropMarks()
    },

    touchEnd(event) {
      if (this.held && this.drag) {
        event.preventDefault()
        const point = event.changedTouches[0]
        this.land(point, this.chipAt(point))
      }
      this.touchStop()
    },

    chipAt(point) {
      const chip = document.elementFromPoint(point.clientX, point.clientY)?.closest('[data-chip]')
      return chip && this.el.contains(chip) ? chip : null
    },

    touchStop() {
      if (!this.held) return
      clearTimeout(this.held.timer)
      this.held.chip.draggable = true
      this.held = null
      this.dragEnd()
    },
  }

  // The linked records as a tree. The server sends every column's key and
  // name; the browser owns which records are open and draws a level only when
  // it opens, so a catalog of thousands of fields costs no markup.
  const LinkedColumns = {
    mounted() {
      this.open = new Set()
      this.el.addEventListener('click', event => this.press(event))
      this.render()
    },

    updated() {
      if (this.source !== this.el.dataset.choices) this.render()
    },

    render() {
      const buttons = [...this.el.querySelectorAll('button')]
      const focused = buttons.indexOf(document.activeElement)
      this.source = this.el.dataset.choices
      const root = {links: new Map(), fields: []}
      for (const [spec, label] of JSON.parse(this.source)) {
        // Group by link key, never by a possibly repeated display name.
        // A count ends at its link. Other paths end in a field.
        const keys = spec.split(':')[0].split('.')
        if (!spec.endsWith(':count')) keys.pop()
        const words = label.split(' › ')
        let node = root
        let path = ''
        for (const key of keys) {
          if (words.length < 2) break
          const name = words.shift()
          path += key + '.'
          if (!node.links.has(key)) node.links.set(key, {name, path, links: new Map(), fields: []})
          node = node.links.get(key)
        }
        node.fields.push({spec, name: words.join(' › ')})
      }
      this.el.querySelector(':scope > ul')?.remove()
      this.el.append(this.level(root))
      // Adding a column takes its button away; stay beside where it was.
      if (focused >= 0) {
        const left = this.el.querySelectorAll('button')
        left[Math.min(focused, left.length - 1)]?.focus({preventScroll: true})
      }
    },

    level(node) {
      const list = document.createElement('ul')
      list.setAttribute('role', 'list')
      for (const field of node.fields) {
        const row = this.row('[data-field]', field.name)
        row.firstElementChild.dataset.spec = field.spec
        row.firstElementChild.setAttribute('aria-label', 'Add ' + field.name)
        list.append(row)
      }
      for (const link of node.links.values()) {
        const row = this.row('[data-link]', link.name)
        row.firstElementChild.dataset.path = link.path
        row.node = link
        list.append(row)
        if (this.open.has(link.path)) this.expand(row)
      }
      return list
    },

    row(kind, name) {
      const row = this.el.querySelector('template' + kind).content.firstElementChild.cloneNode(true)
      row.querySelector('[data-name]').textContent = name
      return row
    },

    expand(row) {
      const list = this.level(row.node)
      list.className = 'pl-4'
      row.append(list)
      row.firstElementChild.setAttribute('aria-expanded', 'true')
    },

    press(event) {
      const button = event.target.closest('button')
      if (!button) return
      const {spec, path} = button.dataset
      if (spec) {
        this.emit(this.el.dataset.gridEvent, {op: 'add', spec})
      } else if (this.open.delete(path)) {
        button.nextElementSibling.remove()
        button.setAttribute('aria-expanded', 'false')
      } else {
        this.open.add(path)
        this.expand(button.parentElement)
      }
    },
  }

  window.BilibiUI.registerHook('FlexTable', FlexTable)
  window.BilibiUI.registerHook('LinkedColumns', LinkedColumns)
})()
