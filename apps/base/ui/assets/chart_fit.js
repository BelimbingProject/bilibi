;(() => {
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
