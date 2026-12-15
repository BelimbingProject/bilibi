// The browser half of the shared calendar (templates/calendar.html,
// src/calendar.rs). Served inside /assets/hooks.js after ui.js.
//
// The hook never writes and never moves a record itself: a drop or a resize
// only reports `calendar_move` (id, version, the wall-clock date and minute the
// item would start at, and its length) and the owner answers. A refused or
// stale move therefore leaves the item exactly where the server drew it. A
// ghost block shows where a drop would land; it is the only element the hook
// adds, and it is removed when the gesture ends.
//
// Drag is off on coarse pointers (touch); "Move…" is the path there, and for
// the keyboard. The month grid moves focus between days with the arrow keys.
//
// A calendar marked `data-creatable` also reports `calendar_slot` for a free
// slot: a click or a drag down a time column (a tap on touch), and a click, a
// tap or Enter on an empty day. Like a move it only reports (date, minute,
// length, lane); the owner opens its own create dialog.
(() => {
  const SNAP_DEFAULT = 15
  const ROW_MINUTES = 5
  const DAY_MINUTES = 24 * 60
  const ITEM = "[data-cal-item]"
  const TARGET = "[data-cal-column], [data-cal-cell]"
  const DEFAULT_SLOT = 60
  const GHOST = "pointer-events-none z-10 col-span-full rounded-sm border-2 border-dashed border-brand-strong bg-brand-surface/50"
  const coarse = () => matchMedia("(pointer: coarse)").matches
  const number = (value, fallback = 0) => {
    const parsed = Number.parseInt(value, 10)
    return Number.isFinite(parsed) ? parsed : fallback
  }

  const Calendar = {
    mounted() {
      this.drag = null
      this.slot = null
      this.resize = null
      this.ghost = null
      this.snap = () => number(this.el.dataset.snap, SNAP_DEFAULT) || SNAP_DEFAULT

      // The minute of the day under the pointer in a time column, snapped.
      this.minuteAt = (column, clientY, round = Math.floor) => {
        const box = column.getBoundingClientRect()
        const fraction = Math.min(Math.max((clientY - box.top) / box.height, 0), 1)
        const snap = this.snap()
        return Math.min(round((fraction * DAY_MINUTES) / snap) * snap, DAY_MINUTES - snap)
      }

      this.showGhost = (column, minute, length) => {
        if (!column.matches("[data-cal-column]")) return this.clearGhost()
        if (!this.ghost) this.ghost = document.createElement("div")
        const first = Math.floor(minute / ROW_MINUTES) + 1
        const rows = Math.max(1, Math.ceil(Math.min(length, DAY_MINUTES - minute) / ROW_MINUTES))
        const className = `${GHOST} row-start-${first} row-span-${rows}`
        if (this.ghost.className !== className) this.ghost.className = className
        this.ghost.setAttribute("aria-hidden", "true")
        if (this.ghost.parentNode !== column) column.appendChild(this.ghost)
      }
      this.clearGhost = () => {
        this.ghost?.remove()
        this.ghost = null
        this.el.querySelectorAll("[data-cal-over]").forEach(cell => {
          cell.classList.remove("bg-brand-surface")
          cell.removeAttribute("data-cal-over")
        })
      }
      this.markCell = cell => {
        if (cell.hasAttribute("data-cal-over")) return
        this.el.querySelectorAll("[data-cal-over]").forEach(other => {
          other.classList.remove("bg-brand-surface")
          other.removeAttribute("data-cal-over")
        })
        cell.classList.add("bg-brand-surface")
        cell.setAttribute("data-cal-over", "")
      }

      // Where a drag over `target` would put the item.
      this.landing = (target, item, clientY) => {
        const lane = target.dataset.lane || ""
        const allDay = item.hasAttribute("data-all-day")
        if (target.matches("[data-cal-column]") && !allDay) {
          const minute = Math.min(Math.max(0, this.minuteAt(target, clientY) - this.drag.grab), DAY_MINUTES - this.snap())
          return {date: target.dataset.date, minute, lane, column: target}
        }
        return {date: target.dataset.date, minute: number(item.dataset.startMinute), lane, column: null}
      }

      this.report = (item, place, length) => {
        const allDay = item.hasAttribute("data-all-day")
        const payload = {
          timezone: this.el.dataset.timezone,
          id: item.dataset.itemId,
          version: item.dataset.version,
          date: place.date,
          lane: place.lane,
        }
        if (allDay) {
          payload.all_day = "true"
          payload.days = number(item.dataset.length, 1)
        } else {
          payload.minute = place.minute
          payload.length = length
        }
        this.emit("calendar_move", payload)
      }

      this.onDragStart = event => {
        const item = event.target instanceof Element ? event.target.closest(ITEM) : null
        if (!item || !item.hasAttribute("data-movable") || !this.el.contains(item) || coarse()) {
          if (item) event.preventDefault()
          return
        }
        const column = item.closest("[data-cal-column]")
        const snap = this.snap()
        const grab = column
          ? Math.round((this.minuteAt(column, event.clientY) - number(item.dataset.startMinute)) / snap) * snap
          : 0
        this.drag = {item, timezone: this.el.dataset.timezone, grab}
        event.dataTransfer.effectAllowed = "move"
        event.dataTransfer.setData("text/plain", item.dataset.itemId)
        item.classList.add("opacity-40")
      }
      this.onDragOver = event => {
        if (!this.drag || this.drag.timezone !== this.el.dataset.timezone) return
        const target = event.target instanceof Element ? event.target.closest(TARGET) : null
        if (!target || !this.el.contains(target)) return this.clearGhost()
        event.preventDefault()
        event.dataTransfer.dropEffect = "move"
        const place = this.landing(target, this.drag.item, event.clientY)
        if (place.column) {
          this.el.querySelectorAll("[data-cal-over]").forEach(cell => {
            cell.classList.remove("bg-brand-surface")
            cell.removeAttribute("data-cal-over")
          })
          this.showGhost(place.column, place.minute, number(this.drag.item.dataset.length, this.snap()))
        } else {
          this.ghost?.remove()
          this.ghost = null
          this.markCell(target)
        }
      }
      this.onDrop = event => {
        if (!this.drag || this.drag.timezone !== this.el.dataset.timezone) return
        const target = event.target instanceof Element ? event.target.closest(TARGET) : null
        if (!target || !this.el.contains(target)) return
        event.preventDefault()
        const item = this.drag.item
        const place = this.landing(target, item, event.clientY)
        const same = place.date === item.dataset.startDate
          && place.minute === number(item.dataset.startMinute)
          && (place.lane === "" || place.lane === item.dataset.lane)
        if (!same) this.report(item, place, number(item.dataset.length))
      }
      this.onDragEnd = () => {
        if (!this.drag) return
        this.drag.item.classList.remove("opacity-40")
        this.drag = null
        this.clearGhost()
      }

      // Resize: the bottom edge of a timed item, by pointer.
      this.onPointerDown = event => {
        const handle = event.target instanceof Element ? event.target.closest("[data-cal-resize]") : null
        if (!handle || event.button !== 0 || coarse()) return
        const item = handle.closest(ITEM)
        const column = item?.closest("[data-cal-column]")
        if (!item || !column || column.dataset.date !== item.dataset.startDate) return
        event.preventDefault()
        try { handle.setPointerCapture(event.pointerId) } catch { /* a synthetic or ended pointer */ }
        const down = event.clientY - column.getBoundingClientRect().top
        this.resize = {item, column, handle, down, timezone: this.el.dataset.timezone, pointer: event.pointerId, length: number(item.dataset.length)}
      }
      // Create: press on a free part of a time column and drag down.
      this.creatable = () => this.el.hasAttribute("data-creatable")
      this.emitSlot = (column, minute, length) => {
        this.emit("calendar_slot", {timezone: this.el.dataset.timezone, date: column.dataset.date, lane: column.dataset.lane || "", minute, length: Math.max(1, Math.min(length, DAY_MINUTES - minute))})
      }
      this.onSlotDown = event => {
        if (!this.creatable() || event.button !== 0 || coarse() || this.resize) return
        const target = event.target instanceof Element ? event.target : null
        const column = target?.closest("[data-cal-column]")
        if (!column || target.closest(ITEM) || !this.el.contains(column)) return
        event.preventDefault()
        try { column.setPointerCapture(event.pointerId) } catch { /* a synthetic or ended pointer */ }
        const from = this.minuteAt(column, event.clientY)
        this.slot = {column, timezone: this.el.dataset.timezone, pointer: event.pointerId, from, length: this.snap(), moved: false}
        this.showGhost(column, from, DEFAULT_SLOT)
      }
      this.onSlotMove = event => {
        const slot = this.slot
        if (!slot || event.pointerId !== slot.pointer) return
        const end = Math.max(slot.from + this.snap(), this.minuteAt(slot.column, event.clientY, Math.ceil))
        slot.length = Math.min(end, DAY_MINUTES) - slot.from
        slot.moved = slot.moved || slot.length > this.snap()
        this.showGhost(slot.column, slot.from, slot.moved ? slot.length : DEFAULT_SLOT)
      }
      this.finishSlot = (event, apply) => {
        const slot = this.slot
        if (!slot || event.pointerId !== slot.pointer) return
        this.slot = null
        try { slot.column.releasePointerCapture(slot.pointer) } catch { /* already released */ }
        this.clearGhost()
        if (apply && slot.timezone === this.el.dataset.timezone) this.emitSlot(slot.column, slot.from, slot.moved ? slot.length : DEFAULT_SLOT)
      }
      // A tap on touch, and a click on an empty day cell with any pointer.
      this.onClick = event => {
        if (!this.creatable()) return
        const target = event.target instanceof Element ? event.target : null
        if (!target || target.closest(`${ITEM}, a, button`)) return
        const column = target.closest("[data-cal-column]")
        if (column && coarse()) {
          this.emitSlot(column, this.minuteAt(column, event.clientY), DEFAULT_SLOT)
          return
        }
        const cell = target.closest("[data-cal-cell]")
        if (cell && !column) {
          this.emit("calendar_slot", {timezone: this.el.dataset.timezone, date: cell.dataset.date, lane: cell.dataset.lane || "", all_day: "true"})
        }
      }

      this.onPointerMove = event => {
        this.onSlotMove(event)
        const state = this.resize
        if (!state || event.pointerId !== state.pointer) return
        const start = number(state.item.dataset.startMinute)
        const snap = this.snap()
        const box = state.column.getBoundingClientRect()
        const moved = Math.round(((event.clientY - box.top - state.down) / box.height) * DAY_MINUTES / snap) * snap
        const length = number(state.item.dataset.length)
        const end = start + Math.max(Math.min(snap, length), length + moved)
        state.length = Math.min(end, DAY_MINUTES) - start
        this.showGhost(state.column, start, state.length)
      }
      this.finishResize = (event, apply) => {
        const state = this.resize
        if (!state || event.pointerId !== state.pointer) return
        this.resize = null
        try { state.handle.releasePointerCapture(state.pointer) } catch { /* already released */ }
        this.clearGhost()
        if (apply && state.timezone === this.el.dataset.timezone && state.length !== number(state.item.dataset.length)) {
          this.report(state.item, {date: state.item.dataset.startDate, minute: number(state.item.dataset.startMinute), lane: state.item.dataset.lane || ""}, state.length)
        }
      }
      this.onPointerUp = event => { this.finishSlot(event, true); this.finishResize(event, true) }
      this.onPointerCancel = event => { this.finishSlot(event, false); this.finishResize(event, false) }

      // The month grid: arrow keys move between days (a grid with one tab stop).
      // When the calendar itself has focus, or nothing on the page does (after
      // a click on an empty part of it), and no text field or dialog does,
      // single keys jump views and ranges: D/W/M/A the view, T today, arrows
      // the previous and next range, and ? the shortcuts legend.
      this.shortcut = key => {
        const views = {d: "day", w: "week", m: "month", a: "agenda"}
        const view = views[key]
        if (view) {
          const link = this.el.querySelector(`#${CSS.escape(this.el.id)}-views a[href*="view=${view}"]`)
          if (link) { link.click(); return true }
        }
        const target = key === "t" ? "-today"
          : key === "arrowleft" ? "-previous"
          : key === "arrowright" ? "-next"
          : key === "?" ? "-shortcuts"
          : null
        const link = target && this.el.querySelector(`#${CSS.escape(this.el.id)}${target}`)
        if (!link) return false
        link.click()
        return true
      }
      this.shortcutsEnabled = event =>
        !event.altKey && !event.ctrlKey && !event.metaKey
        && !(event.target instanceof Element && event.target.closest("input, textarea, select, [contenteditable], [role=textbox]"))
        && !document.querySelector("dialog[open]")

      this.onKeyDown = event => {
        const cell = event.target instanceof Element && event.target.matches("[role=gridcell]") ? event.target : null
        // The grid keeps its own keys (arrows, Home, End, Enter, space); every
        // other single key is a shortcut, unless a text field or dialog holds
        // the focus.
        const gridKey = ["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End", "Enter", " "].includes(event.key)
        if (!(cell && gridKey) && this.shortcutsEnabled(event) && this.shortcut(event.key === "?" ? "?" : event.key.toLowerCase())) {
          event.preventDefault()
          return
        }
        if (!cell || event.altKey || event.ctrlKey || event.metaKey) return
        if ((event.key === "Enter" || event.key === " ") && cell.matches("[data-cal-cell]") && this.creatable()) {
          event.preventDefault()
          this.emit("calendar_slot", {timezone: this.el.dataset.timezone, date: cell.dataset.date, lane: "", all_day: "true"})
          return
        }
        const cells = [...this.el.querySelectorAll("[role=gridcell]")]
        const index = cells.indexOf(cell)
        const step = {ArrowLeft: -1, ArrowRight: 1, ArrowUp: -7, ArrowDown: 7}[event.key]
        let next = index
        if (step !== undefined) next = index + step
        else if (event.key === "Home") next = index - (index % 7)
        else if (event.key === "End") next = index - (index % 7) + 6
        else return
        event.preventDefault()
        const target = cells[Math.min(Math.max(next, 0), cells.length - 1)]
        if (!target || target === cell) return
        cell.tabIndex = -1
        target.tabIndex = 0
        target.focus()
      }

      this.el.addEventListener("dragstart", this.onDragStart)
      this.el.addEventListener("dragover", this.onDragOver)
      this.el.addEventListener("drop", this.onDrop)
      this.el.addEventListener("dragend", this.onDragEnd)
      this.el.addEventListener("pointerdown", this.onPointerDown)
      this.el.addEventListener("pointerdown", this.onSlotDown)
      this.el.addEventListener("click", this.onClick)
      this.el.addEventListener("pointermove", this.onPointerMove)
      this.el.addEventListener("pointerup", this.onPointerUp)
      this.el.addEventListener("pointercancel", this.onPointerCancel)
      this.el.addEventListener("keydown", this.onKeyDown)
      // A key with nothing focused lands on the body or the page's main
      // region, outside the calendar. Only a page's one calendar takes it.
      this.onPageKeyDown = event => {
        if (event.defaultPrevented || this.el.contains(event.target)) return
        const idle = event.target === document.body || event.target === document.getElementById("app-content")
        if (!idle || document.querySelectorAll('[data-hook="Calendar"]').length !== 1) return
        if (this.shortcutsEnabled(event) && this.shortcut(event.key === "?" ? "?" : event.key.toLowerCase())) event.preventDefault()
      }
      document.addEventListener("keydown", this.onPageKeyDown)
    },

    destroyed() {
      this.clearGhost()
      this.el.removeEventListener("dragstart", this.onDragStart)
      this.el.removeEventListener("dragover", this.onDragOver)
      this.el.removeEventListener("drop", this.onDrop)
      this.el.removeEventListener("dragend", this.onDragEnd)
      this.el.removeEventListener("pointerdown", this.onPointerDown)
      this.el.removeEventListener("pointerdown", this.onSlotDown)
      this.el.removeEventListener("click", this.onClick)
      this.el.removeEventListener("pointermove", this.onPointerMove)
      this.el.removeEventListener("pointerup", this.onPointerUp)
      this.el.removeEventListener("pointercancel", this.onPointerCancel)
      this.el.removeEventListener("keydown", this.onKeyDown)
      document.removeEventListener("keydown", this.onPageKeyDown)
    },
  }

  const registry = window.BilibiUI
  if (!registry) throw new Error("calendar.js needs ui.js loaded first")
  registry.registerHook("CalendarHours", {
    mounted() {
      this.position = () => {
        const range = this.el.dataset.range
        const scale = this.el.querySelector("[data-cal-hours]")
        if (this.range === range || !scale?.offsetHeight) return
        this.el.scrollTop = Math.max(0, Number(this.el.dataset.hour) - 1) * scale.offsetHeight / 24
        this.range = range
      }
      this.observer = new ResizeObserver(this.position)
      this.observer.observe(this.el)
      this.position()
    },
    updated() { this.position() },
    destroyed() { this.observer.disconnect() },
  })
  // The shortcuts button toggles the legend the calendar prints under its
  // toolbar; the legend is a plain hidden block, so it needs no state on the
  // server. Both carry data-live-ignore, so the open legend and the button's
  // aria-expanded survive a live patch of the calendar (another range, view or
  // filter), which the server always draws closed.
  registry.registerHook("ShortcutsHelp", {
    mounted() {
      this.toggle = event => {
        const help = document.getElementById(this.el.dataset.help)
        if (!help) return
        event.preventDefault()
        help.hidden = !help.hidden
        this.el.setAttribute("aria-expanded", String(!help.hidden))
      }
      this.el.addEventListener("click", this.toggle)
    },
    destroyed() { this.el.removeEventListener("click", this.toggle) },
  })
  registry.registerHook("Calendar", Calendar)
})()
