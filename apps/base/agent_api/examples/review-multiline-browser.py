#!/usr/bin/env python3
"""Exercise saved-query previews and the shared review card in Chromium."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import tempfile
from threading import Thread


CARD = Path(__file__).parent.parent / "card/review-entries-v1.html"
HOST = r"""<!doctype html>
<meta charset="utf-8">
<title>Saved-query review walkthrough</title>
<output id="result">Waiting for the review card</output>
<script>
const result = document.querySelector('output');
const raw = "SELECT 'first\r\n second\rthird' AS message";
const canonical = "SELECT 'first\n second\nthird' AS message";
const label = "First label\nSecond label";
const description = "Edited first line\nSecond line";
const instance = {label:'Browser walkthrough',origin:location.origin,role:'development'};
const sql = {type:'string',title:'SQL Query'};
const metadata = {type:'string','x-bilibi-review-textarea':true};
const openObject = {type:'object',additionalProperties:true,'x-bilibi-literal-json':true};
const companyInput = {
  name:'Review Company',
  metadata:{restricted:true,tier:'gold'},
  scope_activities:{restricted:true},
};
const emptyCompanyInput = {name:'Empty JSON Company',metadata:{},scope_activities:{}};
const duplicateReason = 'Separate legal entities after review';
let frame, stage = -1, corrected = false, reasonEntered = false;
const structuredFields = ['metadata','scope_activities'];
const companyDraft = () => {
  const draft = {...(stage === 4 ? emptyCompanyInput : companyInput)};
  if (stage === 3 || stage === 4 || reasonEntered) draft.create_anyway = {
    reason:duplicateReason,candidate_ids:stage === 4 ? [] : stage === 6 ? [7,9] : [7],
  };
  return draft;
};

function expect(value, message) {
  if (!value) throw new Error(message);
}
function send(message) {
  frame.contentWindow.postMessage({jsonrpc:'2.0',...message},location.origin);
}
function next() {
  frame?.remove();
  stage++;
  frame = document.createElement('iframe');
  frame.src = '/card';
  document.body.append(frame);
}
function when(selector, callback) {
  const node = frame.contentDocument.querySelector(selector);
  if (!node) return setTimeout(() => when(selector,callback),20);
  try { callback(node); } catch (error) { result.textContent = 'FAIL: ' + error.message; }
}
function verifyPreview(node) {
  expect(node.textContent === canonical, 'Preview must show the exact LF SQL.');
  expect(frame.contentWindow.getComputedStyle(node).whiteSpace === 'pre-wrap',
    'SQL line breaks must be visible.');
  const ordinary = [...frame.contentDocument.querySelectorAll('p.value-line')]
    .find(line => line.textContent.includes('Ordinary  review text'));
  expect(ordinary && frame.contentWindow.getComputedStyle(ordinary).whiteSpace === 'normal',
    'Ordinary review text must keep its spacing rules.');
}
addEventListener('message', event => {
  if (event.source !== frame.contentWindow || event.origin !== location.origin) return;
  const {id,method,params} = event.data;
  const reply = value => send({id,result:value});
  try {
    if (method === 'ui/initialize') {
      reply({hostContext:{},...(stage === 6 ? {hostInfo:{name:'bilibi-browser'}} : {})});
    } else if (method === 'ui/notifications/initialized') {
      if (stage >= 3) {
        const company={title:'Create company',input:{type:'object',
          properties:{name:{type:'string'},metadata:openObject,scope_activities:openObject,
            create_anyway:{type:'object',properties:{reason:{type:'string'},candidate_ids:{type:'array',items:{type:'integer'}}}}},
          required:['name']}};
        const companion={title:'Create affiliation',input:{type:'object',properties:{title:{type:'string'},notes:{type:'string'}}}};
        send({method:'ui/notifications/tool-result',params:{structuredContent:{
          key:'core.company.create',operation:company,
          ...(stage===8 ? {linked:true,descriptions:[company,companion],operations:[
            {key:'core.company.create',input:companyDraft()},
            {key:'core.affiliation.create',input:{title:'Manager',notes:''}}
          ]} : {}),
          entries:[companyDraft()],review_id:'company-review',review_url:location.origin+'/ai/reviews/company-review',instance,plan_max_operations:10,mcp_requests_per_minute:600,review_max_entries:100
        }}});
        return;
      }
      const key = 'core.user.database_query.' + (stage === 2 ? 'duplicate' : 'update');
      const properties = stage === 2 ? {query_id:{type:'integer'}} :
        {sql_query:sql,name:{...metadata,title:'Label'},description:{...metadata,title:'Description'}};
      const input = stage === 0 ? {sql_query:{$ref:7}} : stage === 1 ?
        {sql_query:raw,name:{$ref:'1.id'},description:'First line\r\nSecond line'} : {query_id:4};
      send({method:'ui/notifications/tool-result',params:{structuredContent:{
        key, operation:{title:'Save a database query',input:{type:'object',properties,
          required:Object.keys(properties),'x-bilibi-review-verbatim':['sql_query']}},
        entries:[input],instance,plan_max_operations:10,mcp_requests_per_minute:600,review_max_entries:100
      }}});
    } else if (method === 'tools/call' && params.name === 'plan') {
      const [operation] = params.arguments.operations;
      const input = operation.input;
      if(stage===8) {
        const companion=params.arguments.operations[1].input;
        expect(JSON.stringify(input)===JSON.stringify(companyDraft()) && !Object.hasOwn(companion,'notes'),
          'Company input stays unchanged and optional companion blanks are pruned.');
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{}},{index:1,valid:true,preview:{}}]}});
        when('#approve-reason[data-tone="problem"]', explanation => {
          const doc=frame.contentDocument;
          const title=doc.querySelector('#field-1-title');
          expect(doc.querySelector('#field-0-name')?.tagName==='PRE' &&
            title?.tagName==='INPUT' && !title.disabled &&
            explanation.textContent.includes('Open this review in Bilibi'),
            'The Company step must be read-only while the linked affiliation can be edited.');
          if(companion.title==='Director') {
            expect(title.value==='Director', 'The companion edit must survive the next preview.');
            result.textContent='PASS: saved-query and Company JSON review';
          } else {
            title.value='Director';
            title.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          }
        });
        return;
      }
      if (stage >= 3) {
        expect(JSON.stringify(input) === JSON.stringify(companyDraft()),'Planning dropped literal Company JSON.');
        const changes = structuredFields.filter(field => Object.hasOwn(input,field))
          .map(field => ({field,from:null,to:input[field]}));
        const reasonRequired = stage === 5;
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
          changes,create_anyway:input.create_anyway,duplicates_likely:true,
          duplicate_confirmation_required:reasonRequired,
          duplicate_candidates:stage === 4 ? null : [{id:7,name:'Same Name'},{id:9,name:'Same Name'}]
        }}]}});
        when(reasonRequired ? '#reviews article' : '#approve[aria-disabled="false"]', () => {
          const doc=frame.contentDocument;
          const article=doc.querySelector('#reviews article');
          const approve=doc.querySelector('#approve');
          if(stage === 6 && !reasonEntered) {
            const form=article.querySelector('form');
            expect(form && approve.getAttribute('aria-disabled')==='false',
              'The Bilibi page must offer an optional reason for suggested matches.');
            reasonEntered=true;
            form.querySelector('textarea').value=duplicateReason;
            form.requestSubmit();
            return;
          }
          if(stage !== 6) {
            expect(!doc.querySelector('#editor input, #editor textarea, #editor select, #editor button') &&
              doc.querySelector('#row-actions').hidden && !article.querySelector('form'),
              'Inline Company reviews must only allow approval or decline.');
            expect(doc.querySelector('#browser-edit a')?.pathname==='/ai/reviews/company-review',
              'Editing must open the existing Bilibi review.');
            for(const key of structuredFields) {
              const field=doc.querySelector('#field-0-'+key);
              expect(field?.tagName==='PRE' && JSON.stringify(JSON.parse(field.textContent))===JSON.stringify(companyDraft()[key]),
                'Literal Company JSON must be visible and read-only.');
            }
          }
          if(reasonRequired) {
            expect(approve.getAttribute('aria-disabled')==='true' && article.textContent.includes('Same Name (#7), Same Name (#9)'),
              'Required confirmation must show the matches and block inline approval.');
            next();
            return;
          }
          expect(approve.getAttribute('aria-disabled')==='false',
            'The reviewed override or optional suggestion must allow approval.');
          if(input.create_anyway) expect(article.textContent.includes(duplicateReason),
            'The duplicate reason must be visible before approval.');
          if(stage===3) expect(article.textContent.includes('Companies recorded in history: Same Name (#7)') &&
            article.textContent.includes('Possible duplicates: Same Name (#9)'),
            'Audited candidates must be distinguishable from suggestions.');
          if(stage===4) expect(!article.textContent.includes('Same Name') && !article.textContent.includes('#7') &&
            article.textContent.includes('No company IDs will be recorded in history.'),
            'A redacted review must withhold company identities.');
          approve.click();
        });
        return;
      }
      if (stage === 0 || (stage === 1 && !corrected)) {
        const key = stage === 0 ? 'sql_query' : 'name';
        const invalid = stage === 0 ? 7 : '1.id';
        expect(input[key]?.$ref === invalid,'The card changed the invalid value before validation.');
        const message = 'Expected a string.';
        reply({structuredContent:{valid:false,instance,results:[{
          index:0,valid:false,error:{code:'invalid_input',fields:{[key]:[message]}}
        }]}});
        when('#field-0-'+key+'-error', () => {
          const doc = frame.contentDocument;
          if (!doc.querySelector('#field-0-'+key+'-error').textContent.includes(message)) {
            setTimeout(() => when('#reviews article',() => repair()),20);
          } else {
            repair();
          }
          function repair() {
            const field = doc.querySelector('#field-0-'+key);
            expect(doc.querySelector('#field-0-'+key+'-error').textContent.includes(message),
              'The owner validation did not reach the field.');
            if (stage === 0) {
              expect(field.tagName === 'PRE' && field.textContent === '{"$ref":7}',
                'Invalid SQL must render read-only without becoming a link.');
              next();
            } else {
              expect(field.tagName === 'TEXTAREA' && field.value === '{"$ref":"1.id"}',
                'An ordinary invalid reference must be editable metadata.');
              const sqlField = doc.querySelector('#field-0-sql_query');
              expect(sqlField.tagName === 'PRE' && sqlField.textContent === canonical,
                'SQL must show canonical text in a read-only block.');
              const descriptionField = doc.querySelector('#field-0-description');
              expect(descriptionField.tagName === 'TEXTAREA' &&
                descriptionField.value === 'First line\nSecond line',
                'Metadata must display its line breaks.');
              corrected = true;
              descriptionField.value = description;
              descriptionField.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
              field.value = label;
              field.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            }
          }
        });
        return;
      }
      if (stage === 1) expect(input.sql_query === raw && input.name === label &&
        input.description === description,'Metadata editing rewrote another field.');
      reply({structuredContent:{valid:true,instance,results:[
        {index:0,valid:true,preview:{new:{sql_query:canonical,description:"Ordinary  review text"}}}
      ]}});
      when('#reviews pre', node => {
        verifyPreview(node);
        if (stage === 2) {
          next();
        } else {
          when('#approve[aria-disabled="false"]', button => button.click());
        }
      });
    } else if (method === 'tools/call' && params.name === 'commit') {
      const {input} = params.arguments.operations[0];
      if (stage >= 3) {
        expect(JSON.stringify(input) === JSON.stringify(companyDraft()),'Approval dropped literal Company JSON.');
        reply({structuredContent:{instance,results:[{result:{record:{id:1,...input}}}]}});
        when('#reviews .receipt', () => {
          const json = Object.fromEntries([...frame.contentDocument.querySelectorAll('#reviews article pre')]
            .map(node => [node.previousElementSibling.textContent, JSON.parse(node.textContent)]));
          for (const [label,key] of [['Record · Metadata','metadata'],['Record · Scope Activities','scope_activities']]) {
            expect(JSON.stringify(json[label]) === JSON.stringify(companyDraft()[key]),
              'The receipt omitted or mislabeled '+label+'.');
          }
          reasonEntered=false;next();
        });
        return;
      }
      expect(input.sql_query === raw && input.name === label &&
        input.description === description,
        'Approval changed the reviewed SQL or metadata.');
      reply({structuredContent:{instance,results:[{result:{id:1}}]}});
      next();
    } else if (id) {
      reply({});
    }
  } catch (error) {
    result.textContent = 'FAIL: ' + error.message;
  }
});
next();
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
             f"--user-data-dir={profile}", "--dump-dom", "--virtual-time-budget=12000", origin],
            text=True, capture_output=True, timeout=40, check=True,
        )
    expected = '<output id="result">PASS: saved-query and Company JSON review</output>'
    if expected not in run.stdout:
        raise SystemExit(run.stdout.partition('<output id="result">')[2].partition("</output>")[0]
                         or run.stderr)
    print("PASS: saved-query and Company JSON review")
