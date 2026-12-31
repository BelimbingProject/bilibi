#!/usr/bin/env python3
"""Worksheet prices stay on the money convention in a comma-decimal browser.

Loads the real `worksheet.js` in headless Chromium, forces the Intl default
locale to de-DE (comma decimal, period thousands), and checks that a price
the server would render as 1,234.50 is still 1234.50 after another cell is
edited and saved. A typed or pasted comma decimal (12,50) stays 12,50, and
a grouped formula (1,234) still evaluates. A dropped or refused save stays
retryable, and a reply for earlier edits cannot confirm later ones. A price finer than money (0.0125)
keeps its digits, typed, summed or pasted, and the line rounds half away from
zero. Text that is not a number stays as typed. Also checks focus and a TSV
paste, that a dinar sheet rounds and totals at three places and a yen sheet at
none, that a column with no declared places never rounds, keeps a value's zeros
and writes a tiny sum without an exponent, that a quantity total
keeps its own places, and that a read-only sheet shows its stored figures even
where working them out again would give others, calculating only the missing
ones. A sheet in a form sends nothing and never reads Saved: its rows, a
200-row paste and an undo included, wait in the form's hidden field, and a
paste past the row limit is refused whole. A second page runs the live
patcher over a sheet in a form: an untouched sheet follows the server's rows,
and an edited one keeps them and its form's record version.

Run from a Platform checkout:

    python3 apps/base/ui/examples/worksheet-locale-walkthrough.py

Chromium must be on PATH. The script starts and stops only the browser it
launched.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import json
import os
import shutil
import socket
import subprocess
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "assets"
PROFILE = Path(f"/tmp/bilibi-ws-locale-{os.getpid()}")

COLUMNS = [
    {
        "key": "item",
        "label": "Item",
        "kind": "text",
        "align_right": False,
        "width_class": "",
        "placeholder": "",
        "default_value": "",
        "formula": "",
        "decimals": 2,
        "multiline": False,
    },
    {
        "key": "price",
        "label": "Price",
        "kind": "number",
        "align_right": True,
        "width_class": "w-28",
        "placeholder": "0",
        "default_value": "0",
        "formula": "",
        "decimals": 4,
        "multiline": False,
    },
    {
        "key": "qty",
        "label": "Qty",
        "kind": "number",
        "align_right": True,
        "width_class": "w-28",
        "placeholder": "0",
        "default_value": "0",
        "formula": "",
        "decimals": 2,
        "multiline": False,
    },
    {
        "key": "line",
        "label": "Line",
        "kind": "computed",
        "align_right": True,
        "width_class": "w-28",
        "placeholder": "",
        "default_value": "0.00",
        "formula": "qty * price",
        "decimals": None,
        "multiline": False,
    },
]
SUMMARY = [
    {
        "id": "total",
        "label": "Total",
        "value": "2,469.00",
        "row_formula": "line",
        "emphasize": True,
    }
]


def attribute(value):
    return json.dumps(value, separators=(",", ":")).replace("&", "&amp;").replace('"', "&quot;")


def small_sheet(name, currency, places, rows, stored=None, columns=COLUMNS, extra=(), in_form=False):
    """An editable sheet of (price, quantity) rows, or a read-only one of stored figures."""
    value = "0" if stored is None else stored
    readonly = stored is not None
    summary = [{**SUMMARY[0], "value": value, "row_formula": "line"}, *extra]
    totals = "".join(f'<dd data-grid-total="{s["id"]}">{s["value"]}</dd>' for s in summary)
    body = ""
    for price, qty, *line in rows:
        cells = "".join(
            f'<td><span data-grid-computed="{key}">{value}</span></td>'
            if readonly
            else f'<td><input type="text" data-grid-cell="{key}" data-cell-kind="number" value="{value}"></td>'
            for key, value in (("price", price), ("qty", qty))
        )
        body += f'<tr data-grid-row>{cells}<td><span data-grid-computed="line">{"".join(line)}</span></td></tr>'
    if in_form:
        return f"""<form id="{name}-form"><div id="{name}" data-hook="Worksheet" data-save-event="" data-columns="{attribute(columns)}" data-summary="{attribute(summary)}" data-currency="{currency}" data-places="{places}" data-readonly="false" data-max-rows="200">
<textarea name="lines" data-grid-form-rows hidden>{attribute([{"item": "", "price": p, "qty": q} for p, q in rows])}</textarea>
<span data-grid-status></span><button type="button" data-grid-action="undo">Undo</button>
<table><tbody data-grid-body>{body}</tbody></table>
<dl data-grid-summary>{totals}</dl>
</div></form>"""
    return f"""<div id="{name}" data-hook="Worksheet" data-save-event="save-{name}" data-columns="{attribute(columns)}" data-summary="{attribute(summary)}" data-currency="{currency}" data-places="{places}" data-readonly="{"true" if readonly else "false"}">
<span data-grid-status></span><button data-grid-action="retry" hidden>Retry</button>
<table><tbody data-grid-body>{body}</tbody></table>
<dl data-grid-summary>{totals}</dl>
</div>"""


def page():
    undeclared = [{**c, "decimals": None} if c["kind"] == "number" else c for c in COLUMNS]
    quantity = {"id": "quantity", "label": "Total quantity", "value": "0", "row_formula": "qty", "decimals": 1}
    columns, summary = attribute(COLUMNS), attribute(SUMMARY)
    others = (
        small_sheet("dinar", "KWD", 3, [("0.3335", "1"), ("0.3335", "1")])
        + small_sheet("yen", "JPY", 0, [("0.5", "1"), ("1250", "1")])
        # Worked out again, these lines are 5.03 each and total 10.06.
        + small_sheet("stored", "RM", 2, [("5.025", "1", "5.02"), ("5.025", "1", "5.02")], "1210.04")
        # No stored second line or total: only those are worked out.
        + small_sheet("partial", "RM", 2, [("5.025", "1", "5.02"), ("5.025", "1", "")], "")
        + small_sheet("plain", "JPY", 0, [("=1.001+0.004", "1.5"), ("=0.0125*1", "1.5")],
                      columns=undeclared, extra=[quantity])
        + small_sheet("entered", "RM", 2, [("1210.00", "47.60")], columns=undeclared)
        + small_sheet("entered-stored", "RM", 2, [("1210.00", "47.60")], "0", columns=undeclared)
        + small_sheet("order", "RM", 2, [("18.90", "12")], in_form=True)
    )
    return f"""<!doctype html>
<meta charset="utf-8">
<title>Worksheet money locale</title>
<div id="sheet" data-hook="Worksheet" data-save-event="save-lines" data-columns="{columns}" data-summary="{summary}" data-currency="RM" data-places="2" data-readonly="false" data-min-rows="0" data-max-rows="100">
<div data-grid-toolbar><span data-grid-status></span></div>
<table><tbody data-grid-body>
<tr data-grid-row>
<td data-grid-index>1</td>
<td data-grid-col-idx="0"><input type="text" data-grid-cell="item" data-cell-kind="text" value="Bolt" aria-label="Item, row 1"></td>
<td data-grid-col-idx="1"><input type="text" data-grid-cell="price" data-cell-kind="number" value="1,234.50" aria-label="Price, row 1"></td>
<td data-grid-col-idx="2"><input type="text" data-grid-cell="qty" data-cell-kind="number" value="2" aria-label="Qty, row 1"></td>
<td data-grid-col-idx="3"><span data-grid-computed="line">2,469.00</span></td>
</tr>
<tr data-grid-row data-grid-ghost>
<td data-grid-index>+</td>
<td data-grid-col-idx="0"><input type="text" data-grid-cell="item" data-cell-kind="text" value="" aria-label="New row Item"></td>
<td data-grid-col-idx="1"><input type="text" data-grid-cell="price" data-cell-kind="number" value="" aria-label="New row Price"></td>
<td data-grid-col-idx="2"><input type="text" data-grid-cell="qty" data-cell-kind="number" value="" aria-label="New row Qty"></td>
<td data-grid-col-idx="3"><span data-grid-computed="line"></span></td>
</tr>
</tbody></table>
<dl data-grid-summary><dd data-grid-total="total">RM 2,469.00</dd></dl>
</div>
{others}
<pre id="saved"></pre>
<output id="result">waiting</output>
<script src="/assets/ui.js"></script>
<script src="/assets/worksheet.js"></script>
<script>
document.getElementById('sheet').addEventListener('bilibi:event', (event) => {{
  const detail = event.detail || {{}};
  if (detail.event !== 'save-lines') return;
  document.getElementById('saved').textContent = detail.rows || '';
  detail.onReply?.({{type: 'page', events: [{{name: 'worksheet-save', detail: {{id: 'sheet', saved: true}}}}]}});
}});
</script>
<script>
if (new URLSearchParams(location.search).get('drive') === '1') {{
  const out = document.getElementById('result');
  const fails = [];
  const check = (label, ok, saw) => {{ if (!ok) fails.push(label + '=' + saw); }};
  const finish = () => {{
    out.textContent = fails.length ? ('FAIL: ' + fails.join('; ')) : 'PASS: price 1234.50 unchanged; 12,50 kept; 0.0125 kept; KWD, JPY, stored, missing and quantity totals right; undeclared places never round; a sheet in a form sends nothing';
  }};
  try {{
    const sample = new Intl.NumberFormat(undefined, {{minimumFractionDigits: 2, maximumFractionDigits: 2}}).format(1234.5);
    check('comma-decimal locale', sample === '1.234,50', sample + ' ' + new Intl.NumberFormat().resolvedOptions().locale);
    const price = document.querySelector('tr[data-grid-row]:not([data-grid-ghost]) [data-grid-cell="price"]');
    const qty = document.querySelector('tr[data-grid-row]:not([data-grid-ghost]) [data-grid-cell="qty"]');
    const item = document.querySelector('tr[data-grid-row]:not([data-grid-ghost]) [data-grid-cell="item"]');
    const line = document.querySelector('tr[data-grid-row]:not([data-grid-ghost]) [data-grid-computed="line"]');
    const total = document.querySelector('[data-grid-total="total"]');
    check('shown price', price.value === '1,234.50', price.value);
    const read = (sheet, what) => [...document.querySelectorAll(`#${{sheet}} [data-grid-${{what}}]`)].map((el) => el.textContent.trim()).join(' | ');
    check('dinar lines', read('dinar', 'computed="line"') === '0.334 | 0.334', read('dinar', 'computed="line"'));
    check('dinar total', read('dinar', 'total') === 'KWD 0.668', read('dinar', 'total'));
    check('yen lines', read('yen', 'computed="line"') === '1 | 1,250', read('yen', 'computed="line"'));
    check('yen total', read('yen', 'total') === 'JPY 1,251', read('yen', 'total'));
    check('stored lines', read('stored', 'computed="line"') === '5.02 | 5.02', read('stored', 'computed="line"'));
    check('stored prices', read('stored', 'computed="price"') === '5.025 | 5.025', read('stored', 'computed="price"'));
    check('stored total', read('stored', 'total') === 'RM 1,210.04', read('stored', 'total'));
    check('partial lines', read('partial', 'computed="line"') === '5.02 | 5.03', read('partial', 'computed="line"'));
    check('partial total', read('partial', 'total') === 'RM 10.05', read('partial', 'total'));
    const sums = [...document.querySelectorAll('#plain [data-grid-cell="price"]')].map((el) => el.value).join(' | ');
    check('undeclared sums', sums === '1.005 | 0.0125', sums);
    check('quantity total', read('plain', 'total="quantity"') === '3.0', read('plain', 'total="quantity"'));
    const stored = read('entered-stored', 'computed="price"') + ' | ' + read('entered-stored', 'computed="qty"');
    check('stored as entered', stored === '1,210.00 | 47.60', stored);
    const enteredSheet = document.getElementById('entered');
    let enteredSaved = '';
    const sends = [];
    enteredSheet.addEventListener('bilibi:event', (event) => {{
      enteredSaved = event.detail.rows || '';
      sends.push(event.detail);
    }});
    const cell = (key) => enteredSheet.querySelector(`[data-grid-cell="${{key}}"]`);
    const shown = () => cell('price').value + ' | ' + cell('qty').value;
    const saved = () => {{
      const row = JSON.parse(enteredSaved || '[]')[0] || {{}};
      return row.price + ' | ' + row.qty;
    }};
    const blur = (text) => {{
      cell('price').dispatchEvent(new FocusEvent('focusin', {{bubbles: true}}));
      cell('price').value = text;
      cell('price').dispatchEvent(new FocusEvent('focusout', {{bubbles: true}}));
    }};
    const paste = (text) => {{
      const data = new DataTransfer();
      data.setData('text/plain', text);
      cell('price').dispatchEvent(new ClipboardEvent('paste', {{bubbles: true, cancelable: true, clipboardData: data}}));
    }};
    check('shown as entered', shown() === '1,210.00 | 47.60', shown());
    blur('1210.00');
    check('blurred as entered', shown() === '1,210.00 | 47.60', shown());
    blur('=1/2000000');
    check('tiny sum', cell('price').value === '0.0000005', cell('price').value);
    paste('1210.00\t2.50');
    check('pasted as entered', shown() === '1,210.00 | 2.50', shown());
    check('saved as entered', saved() === '1210.00 | 2.50', saved());
    const status = () => enteredSheet.querySelector('[data-grid-status]').textContent;
    const retry = enteredSheet.querySelector('[data-grid-action="retry"]');
    const reply = saved => sends.at(-1).onReply({{type: 'page', events: [
      {{name: 'worksheet-save', detail: {{id: 'entered', saved}}}},
    ]}});
    sends[0].onReply({{type: 'error'}});
    check('dropped', status() === 'Save unconfirmed' && !retry.hidden, status());
    retry.click();
    check('same rows sent again', sends.length === 2 && sends[1].rows === sends[0].rows, sends.length);
    reply(false);
    check('refused', status() === 'Not saved', status());
    retry.click();
    check('retry after refusal', sends.length === 3, sends.length);
    paste('=1/2000000\t=2.50*2');
    check('pasted tiny sum', shown() === '0.0000005 | 5', shown());
    reply(true);
    check('earlier reply', sends.length === 4 && status() === 'Saving…', status());
    reply(true);
    check('confirmed', status() === 'Saved' && retry.hidden, status());
    check('saved tiny sum', saved() === '0.0000005 | 5', saved());
    // A sheet in a form: the rows wait in the form's field and nothing is sent.
    const order = document.getElementById('order');
    const orderForm = document.getElementById('order-form');
    let orderSends = 0;
    let orderChanges = 0;
    order.addEventListener('bilibi:event', () => {{ orderSends += 1; }});
    orderForm.addEventListener('change', (event) => {{ if (event.target.name === 'lines') orderChanges += 1; }});
    const lines = () => JSON.parse(new FormData(orderForm).get('lines'));
    const orderCell = () => order.querySelector('[data-grid-cell="price"]');
    const orderPaste = (count) => {{
      const data = new DataTransfer();
      data.setData('text/plain', Array.from({{length: count}}, (_, i) => `${{i + 1}}.50\\t${{i + 1}}`).join('\\n'));
      orderCell().dispatchEvent(new ClipboardEvent('paste', {{bubbles: true, cancelable: true, clipboardData: data}}));
    }};
    check('form rows on load', JSON.stringify(lines()) === '[{{"item":"","price":"18.90","qty":"12"}}]', JSON.stringify(lines()));
    orderCell().dispatchEvent(new FocusEvent('focusin', {{bubbles: true}}));
    orderCell().value = '19.90';
    orderCell().dispatchEvent(new Event('input', {{bubbles: true}}));
    check('form rows while typing', lines()[0].price === '19.90', lines()[0].price);
    orderCell().dispatchEvent(new FocusEvent('focusout', {{bubbles: true}}));
    orderCell().dispatchEvent(new FocusEvent('focusin', {{bubbles: true}}));
    orderCell().value = '25';
    orderCell().dispatchEvent(new Event('input', {{bubbles: true}}));
    orderCell().dispatchEvent(new KeyboardEvent('keydown', {{key: 'Escape', bubbles: true, cancelable: true}}));
    check('Escape reaches the form', lines()[0].price === '19.90' && orderChanges === 1, lines()[0].price + ' ' + orderChanges);
    orderChanges = 0;
    orderPaste(201);
    check('paste past the limit refused', lines().length === 1 && lines()[0].price === '19.90', lines().length);
    orderPaste(200);
    check('200 rows pasted', lines().length === 200 && lines()[199].price === '200.50' && lines()[199].qty === '200.00', lines().length);
    check('200 rows total', read('order', 'total') === 'RM 2,696,750.00', read('order', 'total'));
    check('paste announced', orderChanges === 1, orderChanges);
    order.querySelector('[data-grid-action="undo"]').click();
    check('undo reaches the form', lines().length === 1, lines().length);
    check('form sheet sends nothing', orderSends === 0, orderSends);
    check('form sheet never reads Saved', order.querySelector('[data-grid-status]').textContent === '', order.querySelector('[data-grid-status]').textContent);
    check('shown qty', qty.value === '2.00', qty.value);
    check('line', (line.textContent || '').trim() === '2,469.00', (line.textContent || '').trim());
    check('total', (total.textContent || '').trim() === 'RM 2,469.00', (total.textContent || '').trim());
    item.value = 'Bolt edited';
    item.dispatchEvent(new Event('input', {{bubbles: true}}));
    item.dispatchEvent(new FocusEvent('focusout', {{bubbles: true}}));
    setTimeout(() => {{
      try {{
        const saved = JSON.parse(document.getElementById('saved').textContent || '[]');
        const row = saved[0] || {{}};
        check('saved price', row.price === '1234.50', row.price);
        check('saved qty', row.qty === '2.00', row.qty);
        check('saved item', row.item === 'Bolt edited', row.item);
        check('price after save', price.value === '1,234.50', price.value);
        price.dispatchEvent(new FocusEvent('focusin', {{bubbles: true}}));
        check('focused price', price.value === '1234.50', price.value);
        price.dispatchEvent(new FocusEvent('focusout', {{bubbles: true}}));
        check('blurred price', price.value === '1,234.50', price.value);
        const data = new DataTransfer();
        data.setData('text/plain', 'Washer\\t9,876.50\\t4');
        item.dispatchEvent(new ClipboardEvent('paste', {{bubbles: true, cancelable: true, clipboardData: data}}));
        check('pasted price', price.value === '9,876.50', price.value);
        check('pasted line', (line.textContent || '').trim() === '39,506.00', (line.textContent || '').trim());
        const pasted = JSON.parse(document.getElementById('saved').textContent || '[]');
        check('pasted save', pasted[0] && pasted[0].price === '9876.50', pasted[0] && pasted[0].price);
        const commitCell = (field, value, next) => {{
          field.dispatchEvent(new FocusEvent('focusin', {{bubbles: true}}));
          field.value = value;
          field.dispatchEvent(new Event('input', {{bubbles: true}}));
          setTimeout(() => {{
            field.dispatchEvent(new FocusEvent('focusout', {{bubbles: true}}));
            setTimeout(next, 200);
          }}, 0);
        }};
        const settle = (steps, next) => {{
          const step = steps.shift();
          if (!step) return next();
          commitCell(step.field, step.type, () => {{
            check('typed ' + step.type, step.field.value === step.shown, step.field.value);
            if (step.line) {{
              check(step.type + ' line', (line.textContent || '').trim() === step.line, (line.textContent || '').trim());
              check(step.type + ' total', (total.textContent || '').trim() === 'RM ' + step.line, (total.textContent || '').trim());
            }}
            if (step.saved) {{
              const row = JSON.parse(document.getElementById('saved').textContent || '[]')[0] || {{}};
              check(step.type + ' save', row.price === step.saved, row.price);
            }}
            settle(steps, next);
          }});
        }};
        // A price finer than money keeps its digits; 67 x 0.015 is a tie that a double gets wrong.
        const fineprice = () => settle([
          {{field: qty, type: '1000', shown: '1,000.00'}},
          {{field: price, type: '0.0125', shown: '0.0125', line: '12.50', saved: '0.0125'}},
          {{field: price, type: '=12.5/1000', shown: '0.0125', line: '12.50', saved: '0.0125'}},
          {{field: price, type: '0.01255', shown: '0.01255', line: '12.55', saved: '0.01255'}},
          {{field: price, type: '2.500000', shown: '2.50', line: '2,500.00', saved: '2.50'}},
          {{field: qty, type: '67', shown: '67.00'}},
          {{field: price, type: '0.015', shown: '0.015', line: '1.01', saved: '0.015'}},
          {{field: price, type: '=12.5/1,000', shown: '0.0125', line: '0.84', saved: '0.0125'}},
          {{field: price, type: '+0.0125', shown: '0.0125', line: '0.84', saved: '0.0125'}},
          // Not numbers, or too large to write out: kept for the server to refuse.
          ...['0.01.25', '12..5', 'abc', '=1000000000000*1000000000000']
            .map((text) => ({{field: price, type: text, shown: text, saved: text}})),
        ], () => {{
          const sumPaste = new DataTransfer();
          sumPaste.setData('text/plain', 'Nut\\t=12.5/1000\\t1000');
          item.dispatchEvent(new ClipboardEvent('paste', {{bubbles: true, cancelable: true, clipboardData: sumPaste}}));
          check('pasted sum', price.value === '0.0125', price.value);
          check('pasted sum line', (line.textContent || '').trim() === '12.50', (line.textContent || '').trim());
          const row = JSON.parse(document.getElementById('saved').textContent || '[]')[0] || {{}};
          check('pasted sum save', row.price === '0.0125', row.price);
          finish();
        }});
        commitCell(price, '12,50', () => {{
          try {{
            check('typed 12,50', price.value === '12,50', price.value);
            check('typed line', (line.textContent || '').trim() === '0.00', (line.textContent || '').trim());
            check('typed total', (total.textContent || '').trim() === 'RM 0.00', (total.textContent || '').trim());
            const typed = JSON.parse(document.getElementById('saved').textContent || '[]');
            check('typed save', typed[0] && typed[0].price === '12,50', typed[0] && typed[0].price);
            commitCell(price, '=1,234*2', () => {{
              try {{
                check('grouped formula', price.value === '2,468.00', price.value);
                commitCell(price, '=12,50*2', () => {{
                  try {{
                    check('comma formula shown', price.value === '=12,50*2', price.value);
                    check('comma formula line', (line.textContent || '').trim() === '0.00', (line.textContent || '').trim());
                    const formula = JSON.parse(document.getElementById('saved').textContent || '[]');
                    check('comma formula save', formula[0] && formula[0].price === '=12,50*2', formula[0] && formula[0].price);
                    const commaPaste = new DataTransfer();
                    commaPaste.setData('text/plain', 'Nut\\t12,50\\t2');
                    item.dispatchEvent(new ClipboardEvent('paste', {{bubbles: true, cancelable: true, clipboardData: commaPaste}}));
                    check('pasted 12,50', price.value === '12,50', price.value);
                    check('pasted 12,50 line', (line.textContent || '').trim() === '0.00', (line.textContent || '').trim());
                    const kept = JSON.parse(document.getElementById('saved').textContent || '[]');
                    check('pasted 12,50 save', kept[0] && kept[0].price === '12,50', kept[0] && kept[0].price);
                    fineprice();
                  }} catch (error) {{
                    fails.push('drive=' + error.message);
                    finish();
                  }}
                }});
              }} catch (error) {{
                fails.push('drive=' + error.message);
                finish();
              }}
            }});
          }} catch (error) {{
            fails.push('drive=' + error.message);
            finish();
          }}
        }});
      }} catch (error) {{
        fails.push('drive=' + error.message);
        finish();
      }}
    }}, 400);
  }} catch (error) {{
    fails.push('drive=' + error.message);
    finish();
  }}
}}
</script>
"""


def live_page():
    """A sheet in a live form, with the real patcher and a stand-in socket."""
    return """<!doctype html>
<meta charset="utf-8">
<title>Worksheet in a live form</title>
<div id="app-shell"></div>
<div id="app" data-live></div>
<output id="result">waiting</output>
<script>
const columns = [{key: 'name', label: 'Name', kind: 'text', multiline: true}];
const attr = (value) => JSON.stringify(value).replace(/&/g, '&amp;').replace(/"/g, '&quot;');
const render = (version, names) => `<div id="app" data-live><form id="order" data-event="save" data-keep-draft-over-reload>
<input type="hidden" name="version" value="${version}">
<div id="lines" data-hook="Worksheet" data-save-event="" data-columns="${attr(columns)}" data-summary="[]" data-readonly="false" data-max-rows="200">
<textarea name="lines" data-grid-form-rows hidden>${attr(names.map((name) => ({name})))}</textarea>
<button type="button" data-grid-action="undo">Undo</button><button type="button" data-grid-action="delete-row">Delete</button>
<table><tbody data-grid-body data-live-ignore>${names.map((name) => `<tr data-grid-row><td data-grid-index></td><td data-grid-col-idx="0"><textarea data-grid-cell="name" data-cell-kind="text">${name}</textarea></td></tr>`).join('')}</tbody></table>
</div></form></div>`;
document.getElementById('app').outerHTML = render(1, ['Bolt', 'Nut']);
const restoring = location.search === '?restored';
if (restoring) sessionStorage.setItem('bilibi:step-up-draft', JSON.stringify({owner: 'undefined:undefined',
  returnTo: location.href, form: 'order', texts: [['lines', JSON.stringify([{name: 'Kept'}, {name: 'Draft'}])]]}));
window.WebSocket = class {
  static OPEN = 1;
  constructor() { this.readyState = 1; window.standIn = this; }
  send() {}
  close() {}
};
</script>
<script src="/assets/ui.js"></script>
<script src="/assets/worksheet.js"></script>
<script src="/assets/live.js"></script>
<script>
setTimeout(async () => {
  const fails = [];
  const tick = () => new Promise((done) => setTimeout(done, 50));
  const check = (label, saw, want) => { if (saw !== want) fails.push(label + '=' + saw); };
  const form = () => document.getElementById('order');
  const field = () => form().elements.namedItem('lines');
  const cells = () => [...form().querySelectorAll('tr[data-grid-row]:not([data-grid-ghost]) [data-grid-cell]')];
  const state = () => [
    form().elements.namedItem('version').value,
    JSON.parse(field().value).map((row) => row.name).join(','),
    cells().map((cell) => cell.value).join(','),
  ].join(' ');
  const push = async (version, names) => {
    await tick(); // A reply never arrives in the task of the click before it.
    window.standIn.onmessage({data: JSON.stringify({type: 'page', html: render(version, names)})});
    await tick();
  };
  const done = (passed) => {
    document.getElementById('result').textContent = fails.length ? 'FAIL: ' + fails.join('; ') : 'PASS: ' + passed;
  };
  if (restoring) {
    check('a restored draft is shown', state(), '1 Kept,Draft Kept,Draft');
    done('a draft kept over a reload is back in the sheet');
    return;
  }
  try {
    await push(2, ['Bolt', 'Washer', 'Pin']);
    check('untouched sheet follows', state(), '2 Bolt,Washer,Pin Bolt,Washer,Pin');
    cells()[1].dispatchEvent(new FocusEvent('focusin', {bubbles: true}));
    await push(3, ['Bolt', 'Washer', 'Pin']);
    check('focus alone is no draft', state(), '3 Bolt,Washer,Pin Bolt,Washer,Pin');
    const press = (action) => form().querySelector(`[data-grid-action="${action}"]`).click();
    press('delete-row');
    press('undo');
    await push(4, ['Screw', 'Nail']);
    check('an undone sheet follows', state(), '4 Screw,Nail Screw,Nail');
    press('delete-row');
    await push(5, ['Rivet']);
    check('a deleted row is a draft', state(), '4 Nail Nail');
    form().reset();
    await tick();
    await push(6, ['Screw', 'Nail']);
    check('a reset sheet follows', state(), '6 Screw,Nail Screw,Nail');
    cells()[0].focus();
    const kept = cells()[0];
    await push(7, ['Screw', 'Nail']);
    check('same rows keep the cell', String(cells()[0] === kept && document.activeElement === kept), 'true');
    cells()[0].value = 'Rivet';
    cells()[0].dispatchEvent(new Event('input', {bubbles: true}));
    await push(8, ['Screw']);
    check('a typed cell is a draft', state(), '7 Rivet,Nail Rivet,Nail');
    form().reset();
    await tick();
    check('a reset shows the server rows', state(), '7 Screw Screw');
    await push(9, ['Gear', 'Cam']);
    form().reset();
    await tick();
    check('a reset keeps followed rows', state(), '9 Gear,Cam Gear,Cam');
    let announced = 0;
    form().addEventListener('change', (event) => { if (event.target === field()) announced += 1; });
    cells()[0].setSelectionRange(2, 2);
    cells()[0].dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', altKey: true, bubbles: true, cancelable: true}));
    check('Alt+Enter is announced', announced, 1);
  } catch (error) {
    fails.push('drive=' + error.message);
  }
  done('a sheet in a live form follows the draft rules');
}, 100);
</script>
"""


def live_script():
    parts = ("live", "live_replies", "live_patch", "live_intents", "live_navigation")
    script = "".join((ASSETS / f"{part}.js").read_text() for part in parts)
    return script.replace("__BILIBI_EVENT_LIMIT__", "1000000").replace("__BILIBI_EVENT_TOO_LARGE__", '"Too large."')


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path in ("/", "/index.html"):
            body, kind = page().encode(), "text/html; charset=utf-8"
        elif path == "/live":
            body, kind = live_page().encode(), "text/html; charset=utf-8"
        elif path == "/assets/live.js":
            body, kind = live_script().encode(), "text/javascript; charset=utf-8"
        elif path == "/assets/ui.js":
            body, kind = (ASSETS / "ui.js").read_bytes(), "text/javascript; charset=utf-8"
        elif path == "/assets/worksheet.js":
            body, kind = (ASSETS / "worksheet.js").read_bytes(), "text/javascript; charset=utf-8"
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def serve():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    import threading
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server


def ws_connect(url):
    host_port, path = url.split("://", 1)[1].split("/", 1)
    host, port = host_port.split(":")
    key = __import__("base64").b64encode(os.urandom(16)).decode()
    sock = socket.create_connection((host, int(port)))
    sock.sendall(
        f"GET /{path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\n"
        f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode()
    )
    buf = b""
    while b"\r\n\r\n" not in buf:
        buf += sock.recv(4096)
    if b" 101 " not in buf.split(b"\r\n", 1)[0]:
        raise SystemExit(f"devtools handshake failed: {buf[:200]!r}")
    return sock


def ws_send(sock, payload):
    data = json.dumps(payload).encode()
    mask = os.urandom(4)
    frame = bytearray([0x81])
    n = len(data)
    if n < 126:
        frame.append(0x80 | n)
    else:
        frame.append(0x80 | 126)
        frame += n.to_bytes(2, "big")
    frame += mask
    frame += bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    sock.sendall(frame)


def ws_recv(sock):
    def read(n):
        data = b""
        while len(data) < n:
            chunk = sock.recv(n - len(data))
            if not chunk:
                raise SystemExit("devtools closed the socket")
            data += chunk
        return data

    hdr = read(2)
    n = hdr[1] & 0x7F
    if n == 126:
        n = int.from_bytes(read(2), "big")
    elif n == 127:
        n = int.from_bytes(read(8), "big")
    return json.loads(read(n))


class Browser:
    def __init__(self, proc, sock):
        self.proc = proc
        self.sock = sock
        self.next_id = 0

    def call(self, method, params=None, session=None):
        self.next_id += 1
        message = {"id": self.next_id, "method": method}
        if params is not None:
            message["params"] = params
        if session:
            message["sessionId"] = session
        ws_send(self.sock, message)
        while True:
            reply = ws_recv(self.sock)
            if reply.get("id") == self.next_id:
                if "error" in reply:
                    raise SystemExit(f"{method} failed: {reply['error']}")
                return reply.get("result", {})


def launch():
    if PROFILE.exists():
        shutil.rmtree(PROFILE)
    PROFILE.mkdir()
    proc = subprocess.Popen(
        [
            "chromium",
            "--headless=new",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-extensions",
            "--no-first-run",
            "--lang=de-DE",
            "--remote-debugging-port=0",
            f"--user-data-dir={PROFILE}",
            "about:blank",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    port_file = PROFILE / "DevToolsActivePort"
    deadline = time.time() + 15
    while time.time() < deadline and not port_file.exists():
        if proc.poll() is not None:
            raise SystemExit(f"chromium exited {proc.returncode} before opening a debugging port")
        time.sleep(0.05)
    if not port_file.exists():
        proc.terminate()
        raise SystemExit("chromium did not open a debugging port")
    port = port_file.read_text().splitlines()[0]
    version = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/version"))
    browser = Browser(proc, ws_connect(version["webSocketDebuggerUrl"]))
    page = next(t for t in browser.call("Target.getTargets")["targetInfos"] if t["type"] == "page")
    session = browser.call("Target.attachToTarget", {"targetId": page["targetId"], "flatten": True})["sessionId"]
    browser.call("Emulation.setLocaleOverride", {"locale": "de-DE"}, session)
    return browser, session


def stop(browser):
    if browser is None:
        return
    try:
        browser.proc.terminate()
        browser.proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        browser.proc.kill()
    shutil.rmtree(PROFILE, ignore_errors=True)


def main():
    server = serve()
    origin = f"http://127.0.0.1:{server.server_port}"
    browser = None
    try:
        browser, session = launch()
        browser.call("Page.enable", {}, session)
        for path in ("/?drive=1", "/live", "/live?restored"):
            browser.call("Page.navigate", {"url": origin + path}, session)
            deadline = time.time() + 15
            result = "waiting"
            while time.time() < deadline:
                time.sleep(0.2)
                value = browser.call(
                    "Runtime.evaluate",
                    {"expression": "document.getElementById('result')?.textContent", "returnByValue": True},
                    session,
                )
                result = value.get("result", {}).get("value") or ""
                if result.startswith("PASS") or result.startswith("FAIL"):
                    break
            print(result)
            if not result.startswith("PASS"):
                raise SystemExit(1)
    finally:
        stop(browser)
        server.shutdown()


if __name__ == "__main__":
    main()
