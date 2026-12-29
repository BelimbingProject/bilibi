// The browser halves of timestamp display. Served inside /assets/hooks.js after ui.js.
//
// DateTime (every `<time data-hook="DateTime">` the shared templates render,
// and a chart axis `<text>` that carries `data-iso`) keeps a rendered instant
// on the saved display mode. The server decides the `company` and `utc` texts
// and writes both onto the element, so those two modes are a copy, never a
// re-format; `local` is the one mode the server cannot decide, so it is
// formatted here in the reader's own locale. The shell
// publishes the live mode on #app-shell (`data-display-mode`), and one
// observer repaints every mounted instant when it changes.
//
// BrowserTimeZone reports the browser's own zone to the page that mounted it
// as the `browser_timezone` event, once on mount and again whenever the shell
// mode changes: under the local mode only the browser knows which calendar
// day a row is shown on, so a screen whose date filters bound displayed days
// mounts it on the region holding them and recomputes its range without a
// reload. The server validates the name and keeps bounding UTC when it cannot
// honor it. A host whose DOM can survive a server remount supplies a fresh
// data-timezone-request per mount, then clears it after accepting a report.
(() => {
  const SHELL = "#app-shell"
  const shell = () => document.querySelector(SHELL)
  const liveMode = () => shell()?.dataset.displayMode || null
  const browserZone = () => Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC"

  // One observer for the whole page, armed on the first mount and re-armed if
  // the shell element is ever replaced rather than patched.
  const watchers = new Set()
  let observer = null
  let observed = null
  const observeShell = () => {
    const el = shell()
    if (!el || observed === el) return
    observer?.disconnect()
    observer = new MutationObserver(() => {
      for (const watcher of watchers) watcher.modeChanged()
    })
    observer.observe(el, {attributes: true, attributeFilter: ["data-display-mode"]})
    observed = el
  }
  const watch = (hook) => {
    watchers.add(hook)
    observeShell()
  }
  const unwatch = (hook) => {
    watchers.delete(hook)
    // With nothing left to repaint, stop holding a detached shell.
    if (watchers.size === 0) {
      observer?.disconnect()
      observer = null
      observed = null
    }
  }

  // `local` renders the instant in the browser's own zone but in the one
  // Bilibi format the server writes ("6 Nov 2026, 09:13 GMT+8"): day, short
  // English month, year, then a 24-hour clock. The reader's locale is not
  // used, because it would order the fields its own way (11/06/2026) and
  // differ from every server-written date beside it. The zone is named on
  // `datetime` only, where the label qualifies a full date and time.
  const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
  const formatLocal = (value, timeZone, format, precision) => {
    const options = {timeZone, hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit"}
    if (precision === "second") options.second = "2-digit"
    if (format === "datetime") options.timeZoneName = "short"
    const part = {}
    for (const {type, value: text} of new Intl.DateTimeFormat("en-GB", options).formatToParts(value)) part[type] = text
    const date = `${Number(part.day)} ${MONTHS[Number(part.month) - 1]} ${part.year}`
    const clock = `${part.hour}:${part.minute}${precision === "second" ? `:${part.second}` : ""}`
    // The status bar's build label: "1214-20:02".
    if (format === "build") return `${part.month.padStart(2, "0")}${part.day.padStart(2, "0")}-${part.hour}:${part.minute}`
    if (format === "history") return {date, clock}
    if (format === "date") return date
    if (format === "time") return clock
    return `${date}, ${clock}${part.timeZoneName ? ` ${part.timeZoneName}` : ""}`
  }

  // Every write compares first: ui.js reports a text write inside a hooked
  // element as `updated`, and an unconditional write would loop.
  const setText = (el, text) => {
    if (text != null && el.textContent !== text) el.textContent = text
  }

  const DateTime = {
    mounted() {
      watch(this)
      this.render()
    },
    updated() {
      this.render()
    },
    destroyed() {
      unwatch(this)
    },
    modeChanged() {
      this.render()
    },
    render() {
      const raw = (typeof this.el.dateTime === "string" && this.el.dateTime) || this.el.dataset.iso || this.el.getAttribute("datetime") || ""
      const value = new Date(raw)
      if (Number.isNaN(value.getTime())) return
      // An instant given an explicit display context follows that context,
      // not the shell: the caller has already decided what it is showing.
      const shellMode = this.el.dataset.followShell === "true" ? liveMode() : null
      const mode = shellMode || this.el.dataset.mode || "local"
      if (mode === "company" || mode === "utc") {
        this.showServerText(mode === "company" ? this.el.dataset.textCompany : this.el.dataset.textUtc)
        return
      }
      const timeZone = browserZone()
      let text
      try {
        text = formatLocal(value, timeZone, this.el.dataset.format, this.el.dataset.precision)
      } catch {
        // A browser that cannot format this zone falls back to the server's
        // stored-UTC text rather than leaving the previous mode's string.
        this.showServerText(this.el.dataset.textUtc)
        return
      }
      setText(this.el, text)
      if (this.el.dataset.timezone !== timeZone) this.el.dataset.timezone = timeZone
      const title = `Rendered in ${timeZone}`
      if (!("noTitle" in this.el.dataset) && this.el.getAttribute("title") !== title) this.el.setAttribute("title", title)
    },
    showServerText(text) {
      setText(this.el, text)
      if ("timezone" in this.el.dataset) delete this.el.dataset.timezone
      if (this.el.hasAttribute("title")) this.el.removeAttribute("title")
    },
  }

  // History draws the date and clock together so a mode change can move an
  // entry to another day without replacing the entry or losing open details.
  const History = {
    mounted() {
      this.closeDetails = (event) => {
        if (event.key !== "Escape") return
        const details = event.target.closest("details[open]")
        if (!details || !this.el.contains(details)) return
        event.preventDefault()
        event.stopPropagation()
        details.open = false
        details.querySelector("summary")?.focus()
      }
      this.el.addEventListener("keydown", this.closeDetails)
      watch(this)
      this.render()
    },
    updated() {
      this.render()
    },
    modeChanged() {
      this.render()
    },
    destroyed() {
      this.el.removeEventListener("keydown", this.closeDetails)
      unwatch(this)
    },
    render() {
      const mode = liveMode() || this.el.dataset.mode
      const zone = mode === "local" ? browserZone() : null
      let previousDate
      for (const row of this.el.children) {
        const day = row.querySelector("[data-history-day]")
        const time = row.querySelector("[data-history-clock]")
        if (!day || !time) continue
        let shown = {date: day.dataset.company, clock: time.dataset.company}
        if (mode === "utc") {
          shown = {date: day.dataset.utc, clock: time.dataset.utc}
        } else if (zone) {
          try {
            shown = formatLocal(new Date(time.dateTime), zone, "history", "minute")
          } catch {
            shown = {date: day.dataset.utc, clock: time.dataset.utc}
          }
        }
        setText(day, shown.date)
        setText(time, shown.clock)
        const hidden = shown.date === previousDate
        if (day.hidden !== hidden) day.hidden = hidden
        previousDate = shown.date
      }
    },
  }

  const BrowserTimeZone = {
    mounted() {
      watch(this)
      this.report()
    },
    updated() {
      const request = this.el.dataset.timezoneRequest
      if (request && request !== this.reportedRequest) this.report()
    },
    destroyed() {
      unwatch(this)
    },
    // A saved top-bar mode changes displayed calendar days as well as labels,
    // so the host recomputes its range from the freshly authorized preference.
    modeChanged() {
      this.report()
    },
    report() {
      this.reportedRequest = this.el.dataset.timezoneRequest
      const grid = this.el.dataset.gridEvent
      const payload = {timezone: browserZone(), history: "replace", passive: true}
      if (grid) payload.op = "browser_timezone"
      this.emit(grid || "browser_timezone", payload)
    },
  }

  const registry = window.BilibiUI
  if (!registry) throw new Error("datetime.js needs ui.js loaded first")
  registry.registerHook("DateTime", DateTime)
  registry.registerHook("History", History)
  registry.registerHook("BrowserTimeZone", BrowserTimeZone)
})()
