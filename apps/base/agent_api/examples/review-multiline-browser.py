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
const companyKey = 'core.company.create';
const companion = {key:'core.user.sso.configure',title:'Edit provider',input:{type:'object',
  properties:{client_secret:{type:'string',writeOnly:true}}}};
const companionInput = {configuration:'provider configuration'};
let frame, stage = -1, corrected = false, cleared = false, reasonEntered = false, lockToggled = false;
let optionalReasonEntered = false;
const structuredFields = ['metadata','scope_activities'];
const companyDraft = () => {
  const draft = {...(stage === 4 ? emptyCompanyInput : companyInput)};
  if (stage === 4 && cleared) structuredFields.forEach(key => delete draft[key]);
  if (stage !== 5 || reasonEntered) draft.create_anyway = {
    reason:duplicateReason,candidate_ids:stage === 4 ? [] : stage === 5 ? [7,9] : [7],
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
      reply({hostContext:{},...(stage === 7 ? {hostInfo:{name:'bilibi-browser'}} : {})});
    } else if (method === 'ui/notifications/initialized') {
      if (stage >= 3) {
        const operation = {title:'Create company',input:{type:'object',
            properties:{name:{type:'string'},metadata:openObject,scope_activities:openObject,
              create_anyway:{type:'object',properties:{reason:{type:'string'},candidate_ids:{type:'array',items:{type:'integer'}}}}},
            required:['name']}};
        send({method:'ui/notifications/tool-result',params:{structuredContent:{
          key:companyKey,operation,
          entries:stage >= 8 ? [companyInput] : stage === 6 ? [companyDraft(),{name:'Other Company'}] : [companyDraft()],
          instance,plan_max_operations:10,mcp_requests_per_minute:600,review_max_entries:100,
          ...(stage === 6 ? {review_id:'subset-review'} : {}),
          ...(stage >= 8 ? {review_id:'suggest-review'} : {}),
          ...([5,7].includes(stage) ? {
            review_id:stage === 5 ? 'original-review' : 'replacement-review',
            linked:true,descriptions:[operation,stage === 5 ?
              {...companion,input:{...companion.input,required:['client_secret']}} : companion],
            operations:[{key:companyKey,input:companyDraft()},
              {key:companion.key,input:{...companionInput,...(stage === 7 ? {client_secret:null} : {})}}]
          } : {})
        }}});
        if (stage === 7) when('#approve-reason[data-tone="problem"]', node => {
          expect(node.textContent.includes('re-enter Client Secret'),'The trusted card must ask for re-entry.');
          const password=frame.contentDocument.querySelector('input[type="password"]');
          expect(password?.value === '','The saved draft must contain no secret.');
          password.value='re-entered example value';
          password.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
        });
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
      if (stage >= 8) {
        const candidates=stage === 9 ? null : [{id:7,name:'Existing company'}];
        if(optionalReasonEntered) expect(input.create_anyway?.reason === duplicateReason &&
          JSON.stringify(input.create_anyway?.candidate_ids) === (stage === 9 ? '[]' : '[7]'),
          'The optional reason check must use only candidates visible in the owner preview.');
        else expect(!Object.hasOwn(input,'create_anyway'),'Suggested matches must leave the override optional.');
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
          duplicates_likely:true,duplicate_confirmation_required:false,
          duplicate_candidates:candidates,create_anyway:input.create_anyway
        }}]}});
        when('#approve[aria-disabled="false"]', button => {
          const article=frame.contentDocument.querySelector('#reviews article');
          if(optionalReasonEntered) {
            expect(article.textContent.includes(duplicateReason) &&
              article.textContent.includes(stage === 9 ? 'No company IDs will be recorded in history.' :
                'Companies recorded in history: Existing company (#7)'),
              'The optional override must show what will enter history.');
            if(stage === 9) expect(!article.textContent.includes('Existing company'),
              'The optional override must respect candidate redaction.');
          } else {
            const form=article.querySelector('form');
            expect(form,'Suggested matches must offer an optional reason form.');
            if(stage !== 10) {
              optionalReasonEntered=true;
              form.querySelector('textarea').value=duplicateReason;
              form.requestSubmit();
              return;
            }
          }
          button.click();
        });
        return;
      }
      if (stage === 7) {
        expect(params.arguments.operations[1].input.client_secret === 're-entered example value',
          'The replacement must not check with an omitted write-only edit.');
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{}},{index:1,valid:true,preview:{}}]}});
        when('#approve[aria-disabled="false"]', button => button.click());
        return;
      }
      if (stage === 6) {
        expect(JSON.stringify(input) === JSON.stringify(companyDraft()),
          'An excluded row must keep the original override and structured fields.');
        reply({structuredContent:{valid:true,instance,results:params.arguments.operations.map((_,index)=>({index,valid:true,preview:{}}))}});
        if (lockToggled) when('#approve[aria-disabled="false"]', button => button.click());
        else when('#approve[aria-disabled="false"]', () => {
          const doc=frame.contentDocument;
          const toggle=checked=>{
            const include=doc.querySelector('input[aria-label="Include entry 1"]');
            include.checked=checked;
            include.dispatchEvent(new frame.contentWindow.Event('change',{bubbles:true}));
          };
          toggle(false);
          for (const label of ['Clear Metadata','Clear Scope Activities','Clear Create Anyway']) {
            const clear=[...doc.querySelectorAll('tr[data-state="excluded"] button')].find(control=>control.textContent===label);
            expect(clear?.disabled,'Excluded rows must disable '+label+'.');
            clear.dispatchEvent(new frame.contentWindow.MouseEvent('click',{bubbles:true}));
          }
          lockToggled=true;
          toggle(true);
          const second=doc.querySelector('input[aria-label="Include entry 2"]');
          second.checked=false;
          second.dispatchEvent(new frame.contentWindow.Event('change',{bubbles:true}));
        });
        return;
      }
      if (stage >= 3) {
        expect(JSON.stringify(input) === JSON.stringify(companyDraft()),'Planning dropped literal Company JSON.');
        const changes = structuredFields.filter(field => Object.hasOwn(input,field))
          .map(field => ({field,from:null,to:input[field]}));
        const reasonRequired = stage === 5 && !reasonEntered;
        const results=[{index:0,valid:true,preview:{
          changes,create_anyway:input.create_anyway,duplicates_likely:true,
          duplicate_confirmation_required:reasonRequired,
          duplicate_candidates:stage === 4 ? null : [{id:7,name:'Same Name'},{id:9,name:'Same Name'}]
        }}];
        if(stage===5)results.push({index:1,valid:true,preview:{}});
        reply({structuredContent:{valid:true,instance,results}});
        if (reasonRequired) {
          when('#reviews article form', form => {
            const approve=frame.contentDocument.querySelector('#approve');
            expect(approve.getAttribute('aria-disabled')==='true',
              'The required override must block approval.');
            expect(frame.contentDocument.querySelector('#reviews article').textContent.includes('Same Name (#7), Same Name (#9)'),
              'The blocked review must still show the suggested matches.');
            reasonEntered=true;
            form.querySelector('textarea').value=duplicateReason;
            form.requestSubmit();
            const password=frame.contentDocument.querySelector('input[type="password"]');
            password.value='original example value';
            password.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          });
          return;
        }
        when('#approve[aria-disabled="false"]', button => {
          const doc=frame.contentDocument;
          for (const key of structuredFields) {
            const field=doc.querySelector('#field-0-'+key);
            if (stage === 4 && cleared) {
              expect(field?.value === '', 'Clearing must omit the field instead of setting an empty object.');
            } else {
              expect(field?.tagName === 'TEXTAREA' && !field.disabled &&
                JSON.stringify(JSON.parse(field.value)) === JSON.stringify(companyDraft()[key]),
                'Literal Company JSON was not editable.');
            }
          }
          const review=doc.querySelector('#reviews article').textContent;
          expect(review.includes('Reason for creating another company') && review.includes(duplicateReason),
            'The audit reason must be visible before approval.');
          if (stage === 3) {
            expect(review.includes('Companies recorded in history: Same Name (#7)') &&
              review.includes('Possible duplicates: Same Name (#9)'),
              'Audit records and suggestions with the same name must be distinguishable.');
          } else if (stage === 4) {
            expect(!review.includes('Same Name') && !review.includes('#7') &&
              review.includes('No company IDs will be recorded in history.'),
              'A redacted review must keep the reason and withhold company identities.');
            if (!cleared) {
              for (const label of ['Clear Metadata','Clear Scope Activities']) {
                const clear=[...doc.querySelectorAll('#editor button')].find(control=>control.textContent===label);
                expect(clear && !clear.disabled,'Optional structured fields must be clearable.');
                clear.click();
              }
              cleared=true;
              return;
            }
          } else {
            expect(review.includes('Companies recorded in history: Same Name (#7), Same Name (#9)'),
              'Approval after entering a reason must list both audited records.');
          }
          button.click();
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
    } else if (method === 'tools/call' && params.name === 'review_entries' && [8,9].includes(stage)) {
      const {replaces,company_browser_handoff,entries}=params.arguments;
      expect(replaces === 'suggest-review' && company_browser_handoff === true &&
        entries[0].create_anyway?.reason === duplicateReason &&
        JSON.stringify(entries[0].create_anyway?.candidate_ids) === (stage === 9 ? '[]' : '[7]'),
        'The optional override must pass the reviewed reason and visible IDs to the trusted browser.');
      reply({structuredContent:{review_id:'replacement-review',review_url:location.origin+'/ai/reviews/replacement-review'}});
      when('#status a', link => {
        expect(link.pathname === '/ai/reviews/replacement-review','The optional override must link to the trusted review.');
        optionalReasonEntered=false;
        next();
      });
    } else if (method === 'tools/call' && params.name === 'review_entries' && stage === 5) {
      expect(params.arguments.replaces === 'original-review' && params.arguments.company_browser_handoff === true &&
        JSON.stringify(params.arguments.operations) === JSON.stringify([
          {key:companyKey,input:companyDraft()},
          {key:companion.key,input:{...companionInput,client_secret:null}}
        ]),
        'The edited approval must transfer the checked draft into the Bilibi browser review.');
      reply({structuredContent:{review_id:'replacement-review',review_url:location.origin+'/ai/reviews/replacement-review'}});
      when('#status a', link => {
        expect(link.pathname === '/ai/reviews/replacement-review','The handoff must open the replacement review.');
        next();
      });
    } else if (method === 'tools/call' && params.name === 'commit') {
      const {input} = params.arguments.operations[0];
      if (stage === 7) {
        expect(params.arguments.operations[1].input.client_secret === 're-entered example value',
          'The approved replacement must include the re-entered value.');
        reply({structuredContent:{instance,results:[{result:{id:1}},{result:{id:2}}]}});
        next();
        return;
      }
      if ([8,9].includes(stage)) {
        expect(params.arguments.review_id === 'suggest-review' && input.create_anyway?.reason === duplicateReason,
          'The edited approval must submit the checked reason with its review ID.');
        reply({isError:true,structuredContent:{error:'browser_review_required'}});
        return;
      }
      if (stage === 10) {
        expect(params.arguments.review_id === 'suggest-review' && !Object.hasOwn(input,'create_anyway'),
          'Approval without an optional reason must submit the unchanged draft.');
        reply({structuredContent:{instance,results:[{result:{id:1}}]}});
        result.textContent = 'PASS: saved-query and Company JSON review';
        return;
      }
      if (stage === 6) {
        expect(params.arguments.review_id === 'subset-review' && params.arguments.operations.length === 1 &&
          JSON.stringify(input) === JSON.stringify(companyDraft()),
          'The untouched subset must keep inline approval and preserve its draft.');
        reply({structuredContent:{instance,results:[{result:{id:1}}]}});
        next();
        return;
      }
      if (stage === 5) {
        expect(params.arguments.operations[1].input.client_secret === 'original example value',
          'The checked operation contained an entered write-only edit.');
        reply({isError:true,structuredContent:{error:'browser_review_required'}});
        return;
      }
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
          next();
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
