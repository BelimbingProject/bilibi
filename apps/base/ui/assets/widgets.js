// The dashboard's DashboardSort, the form Fold and LocationAction.
;(() => {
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

  for (const [name, hook] of Object.entries({DashboardSort, Fold, LocationAction})) {
    window.BilibiUI.registerHook(name, hook)
  }
})()
