// The date, date-and-time and time boxes (DateInput).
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
