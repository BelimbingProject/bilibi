#!/usr/bin/env python3
"""Exercise the shared review card's SQL preview, editing, plan and approval in Chromium."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import tempfile
from threading import Thread


CARD = Path(__file__).parent.parent / "card/review-entries-v1.html"
HOST = r"""<!doctype html>
<meta charset="utf-8">
<title>Multiline review walkthrough</title>
<output id="result">Waiting for the review card</output>
<script>
const result = document.querySelector('output');
const frame = document.createElement('iframe');
const key = 'core.user.database_query.update';
const drafts = [
  "\nSELECT 'first\r\n\n second\rX\nthird\nfourth\r\n\n last' AS message,\n  2 AS marker  ",
  "\nSELECT 'first\r\n\n second\rX\nthird\nfourth\r\n\n last' AS message,\n  7 AS marker  ",
  "\nSELECT 'first\n second\rX\nthird\nfourth\r\n\n last' AS message,\n  7 AS marker  ",
  "\nSELECT 'first\n second\rX\nthird\nfourth\n\n last' AS message,\n  7 AS marker  ",
];
const limit = 100000;
const sqlPrefix = "SELECT 2\n-- ";
drafts.push(sqlPrefix + "😀".repeat(limit - sqlPrefix.length));
const instance = {label:'Browser walkthrough', origin:location.origin, role:'development'};
let plans = 0, checkedInvalid = false;

function expect(value, message) {
  if (!value) throw new Error(message);
}
function send(message) {
  frame.contentWindow.postMessage({jsonrpc:'2.0', ...message}, location.origin);
}
function previewAndControl(expected) {
  const doc = frame.contentDocument;
  const line = [...doc.querySelectorAll('#reviews .value-line')]
    .find(node => node.textContent.endsWith(expected));
  expect(line, 'The preview lost or changed SQL whitespace.');
  expect(frame.contentWindow.getComputedStyle(line).whiteSpace === 'pre-wrap',
    'The visible preview collapses SQL whitespace.');
  const editor = doc.querySelector('#field-0-sql_query');
  expect(editor?.tagName === 'TEXTAREA', 'SQL needs a multiline editor.');
  expect(editor.maxLength === -1, 'The browser must not truncate the input in UTF-16 units.');
  expect(editor.value === expected.replace(/\r\n?/g, '\n'), 'The editor lost SQL whitespace.');
  return editor;
}
function ready(callback) {
  const button = frame.contentDocument.querySelector('#approve');
  if (button.getAttribute('aria-disabled') !== 'false') {
    setTimeout(() => ready(callback), 20);
    return;
  }
  try { callback(button); } catch (error) { result.textContent = 'FAIL: ' + error.message; }
}
function edit(editor, start, end, type, replacement) {
  const view = frame.contentWindow;
  editor.setSelectionRange(start, end);
  editor.dispatchEvent(new view.InputEvent('beforeinput', {bubbles:true,inputType:type}));
  editor.setRangeText(replacement, start, type === 'deleteContentForward' && start === end ? start + 1 : end, 'end');
  editor.dispatchEvent(new view.InputEvent('input', {bubbles:true,inputType:type}));
}
function paste(editor, start, end, text) {
  const view = frame.contentWindow;
  editor.setSelectionRange(start, end);
  const clipboardData = new view.DataTransfer();
  clipboardData.setData('text/plain', text);
  const event = new view.ClipboardEvent('paste',{bubbles:true,cancelable:true,clipboardData});
  if (editor.dispatchEvent(event)) edit(editor, start, end, 'insertFromPaste', text);
}
function expectRefusal(editor, expected, message) {
  expect(editor.value === expected.replace(/\r\n?/g, '\n'), 'A refused edit changed the visible draft.');
  expect(editor.ownerDocument.querySelector('#field-0-sql_query-error').textContent.includes(message),
    'The refusal was not shown.');
}
function refusedHistory(editor, type, expected) {
  const view = frame.contentWindow;
  const before = new view.InputEvent('beforeinput',{bubbles:true,cancelable:true,inputType:type});
  expect(!editor.dispatchEvent(before), 'History must be canceled before it changes the draft.');
  editor.value = "SELECT 'restored\nvalue'";
  editor.dispatchEvent(new view.InputEvent('input',{bubbles:true,inputType:type}));
  expectRefusal(editor, expected, 'Undo and Redo are unavailable');
}
addEventListener('message', event => {
  if (event.source !== frame.contentWindow || event.origin !== location.origin) return;
  const {id, method, params} = event.data;
  const reply = value => send({id, result:value});
  try {
    if (method === 'ui/initialize') {
      reply({hostContext:{}});
    } else if (method === 'ui/notifications/initialized') {
      send({method:'ui/notifications/tool-result',params:{structuredContent:{
        key, operation:{title:'Save a database query', input:{type:'object',
          required:['sql_query'], properties:{
            sql_query:{type:'string',title:'SQL Query',maxLength:limit,'x-bilibi-multiline':true}
          }}}, entries:[{sql_query:123}], instance,
        plan_max_operations:10, mcp_requests_per_minute:600, review_max_entries:100
      }}});
    } else if (method === 'tools/call' && params.name === 'plan') {
      const [operation] = params.arguments.operations;
      if (!checkedInvalid) {
        expect(operation.input.sql_query === 123, 'The untouched invalid value was changed before validation.');
        checkedInvalid = true;
        reply({structuredContent:{valid:false,instance,results:[{
          index:0,valid:false,error:{code:'invalid_input',fields:{sql_query:['Expected a string.']}}
        }]}});
        const correctInvalid = () => {
          const doc = frame.contentDocument;
          if (!doc.querySelector('#field-0-sql_query-error')?.textContent.includes('Expected a string.')) {
            setTimeout(correctInvalid, 20);
            return;
          }
          try {
            const editor = doc.querySelector('#field-0-sql_query');
            expect(editor.value === '123', 'The invalid value is unavailable for correction.');
            paste(editor, 0, editor.value.length, drafts[0]);
          } catch (error) { result.textContent = 'FAIL: ' + error.message; }
        };
        setTimeout(correctInvalid, 20);
        return;
      }
      const step = plans++;
      const expected = drafts[step];
      expect(operation.input.sql_query === expected, 'The dry run got different SQL.');
      reply({structuredContent:{valid:true,instance,results:[
        {index:0,valid:true,preview:{before:{description:"Previous description"},after:{...operation.input,description:""}}}
      ]}});
      ready(button => {
        const editor = previewAndControl(expected);
        const review = editor.ownerDocument.querySelector('#reviews');
        expect(review.textContent.includes('Previous description → Empty'),
          'The review does not show the description being cleared.');
        if (step === 0) {
          const marker = editor.value.indexOf('2 AS marker');
          edit(editor, marker, marker + 1, 'insertText', '7');
        } else if (step === 1) {
          const firstBreak = editor.value.indexOf("first") + "first".length;
          edit(editor, firstBreak, firstBreak, 'deleteContentForward', '');
        } else if (step === 2) {
          const firstBreak = editor.value.indexOf("fourth") + "fourth".length;
          paste(editor, firstBreak, firstBreak + 1, '\n');
        } else if (step === 3) {
          const middle = editor.value.indexOf('X');
          edit(editor, middle, middle + 1, 'deleteContentForward', '');
          expectRefusal(editor, expected, 'would change the line breaks');
          paste(editor, middle, middle, '\n');
          expectRefusal(editor, expected, 'would change the line breaks');
          paste(editor, 0, editor.value.length, drafts.at(-1));
          refusedHistory(editor, 'historyUndo', drafts.at(-1));
          refusedHistory(editor, 'historyRedo', drafts.at(-1));
        } else {
          edit(editor, editor.value.length, editor.value.length, 'insertText', 'a');
          expectRefusal(editor, expected, 'at most 100000 characters');
          paste(editor, editor.value.length, editor.value.length, 'a');
          expectRefusal(editor, expected, 'at most 100000 characters');
          const newline = editor.value.indexOf('\n');
          paste(editor, newline, newline + 1, '\r\n');
          expectRefusal(editor, expected, 'at most 100000 characters');
          button.click();
        }
      });
    } else if (method === 'tools/call' && params.name === 'commit') {
      expect(params.arguments.operations[0].input.sql_query === drafts.at(-1),
        'Approve got SQL different from the reviewed edit.');
      reply({structuredContent:{instance,results:[{result:{id:1}}]}});
      result.textContent = 'PASS: multiline SQL review';
    } else if (id) {
      reply({});
    }
  } catch (error) {
    result.textContent = 'FAIL: ' + error.message;
  }
});
frame.src = '/card';
document.body.append(frame);
</script>
"""


class Walkthrough(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path not in ("/", "/card"):
            self.send_error(404)
            return
        try:
            page = HOST.encode() if self.path == "/" else CARD.read_bytes()
        except OSError as error:
            self.send_error(500, str(error))
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(page)

    def log_message(self, *_args):
        pass


@contextmanager
def serve():
    with ThreadingHTTPServer(("127.0.0.1", 0), Walkthrough) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    with serve() as origin, tempfile.TemporaryDirectory(dir=".") as profile:
        run = subprocess.run(
            ["chromium", "--headless", "--no-sandbox", "--disable-dev-shm-usage",
             f"--user-data-dir={profile}", "--dump-dom", "--virtual-time-budget=8000", origin],
            text=True, capture_output=True, timeout=40, check=True,
        )
    expected = '<output id="result">PASS: multiline SQL review</output>'
    if expected not in run.stdout:
        raise SystemExit(run.stdout.partition('<output id="result">')[2].partition("</output>")[0]
                         or run.stderr)
    print("PASS: multiline SQL review")
