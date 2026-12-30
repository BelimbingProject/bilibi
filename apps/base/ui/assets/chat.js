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
})();
