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
const correctedReason = 'Separate legal entities in different jurisdictions';
let recoveredFinishClicked = false, concurrentCommitSent = false, concurrentOutcomeSent = false, receiptRefreshFailed = false, liveSave = false;
let frame, stage = -1, corrected = false, objectsEntered = false, jsonRecovered = false, reasonStage = 0, clearing = false, checkedOperations;
const structuredFields = ['metadata','scope_activities'];
const importInstance = {...instance,label:'Production',role:'Production',environment:'production'};
const importRows = Array.from({length:426},(_,i)=>({
  name:'Company '+(i+1),code:'company_'+(i+1),metadata:{source_customer_codes:[i+1]},
}));
let importCommits = 0, recoveredCommits = 0, outcomeAcknowledged = false;
const companyDraft = () => {
  if(stage===10) return objectsEntered ? companyInput : {name:companyInput.name};
  if(stage===18) return objectsEntered ? {name:companyInput.name,metadata:{id:9007199254740991}} : {name:companyInput.name};
  if(stage===13) return {...companyInput,create_anyway:{reason:duplicateReason,candidate_ids:[]}};
  if(stage===15) return {...companyInput,name:reasonStage===0?'':companyInput.name,
    create_anyway:{reason:duplicateReason,candidate_ids:[7]}};
  if(stage===17) {
    if(reasonStage===0) return {...companyInput};
    return {...companyInput,create_anyway:{
      reason:reasonStage===2?correctedReason:duplicateReason,candidate_ids:[7,9],
    }};
  }
  const draft = {...(stage === 4 ? emptyCompanyInput : companyInput)};
  if (stage === 3 || stage === 4 || (stage===6 || (stage===7 && reasonStage>=2))) draft.create_anyway = {
    reason:stage===6&&reasonStage===3?correctedReason:duplicateReason,candidate_ids:stage===4?[]:stage===7?[7,9]:[7],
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
  stage++;reasonStage=stage===6?2:0;objectsEntered=false;
  concurrentCommitSent=false;concurrentOutcomeSent=false;
  frame = document.createElement('iframe');
  frame.src = '/card';
  frame.width = stage===16 ? '1260' : '600';
  frame.height = '780';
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
      reply({hostContext:stage===16?{theme:'dark'}:{},...([6,7,10,11,12,13,14,15,16].includes(stage)||stage>=17 ? {hostInfo:{name:'bilibi-browser'}} : {})});
    } else if (method === 'ui/notifications/initialized') {
      if (stage >= 3) {
        const company={title:'Create company',input:{type:'object',
          properties:{name:{type:'string'},metadata:openObject,scope_activities:openObject,
            create_anyway:{type:'object',properties:{reason:{type:'string'},candidate_ids:{type:'array',items:{type:'integer'}}}}},
          required:['name']}};
        const companion={title:'Create affiliation',input:{type:'object',required:['person_id','organisation_id'],
          properties:{person_id:{type:'integer'},organisation_id:{type:'integer'},title:{type:'string',maxLength:160}}}};
        const update={title:'Update company',input:{type:'object',required:['company_id','version','fields'],
          properties:{company_id:{type:'integer'},version:{type:'integer'},fields:{type:'object',properties:{
            name:{type:'string'},legal_name:{type:'string',nullable:true},registration_number:{type:'string',nullable:true}
          }}}}};
        send({method:'ui/notifications/tool-result',params:{structuredContent:{
          key:'core.company.create',operation:company,
          ...([8,9,11].includes(stage) ? {linked:true,descriptions:stage!==9?[company,companion,update]:[company,companion],operations:[
            {key:'core.company.create',input:companyDraft()},
            {key:'core.affiliation.create',input:{person_id:4,organisation_id:{$ref:'1.id'},title:stage===9?'Manager':''}},
            ...(stage!==9?[{key:'core.company.update',input:{company_id:12,version:1,fields:{
              name:'New trading name',legal_name:stage===8?'':'Old Legal Name',registration_number:''
            }}}]:[])
          ]} : {}),
          entries:stage===16?importRows:stage===19?[{},{name:'Batch One'},{name:'Batch Two'},{name:'Edited before interruption'},{name:'Left out'}]:stage===20?[{},{}]:stage>=21?['First','Second','Unchanged','Before edit','Excluded'].map(name=>({name})):[companyDraft()],
          ...([19,20].includes(stage)?{review_unchanged:stage===19?[1,2]:[],committed_batches:[{rows:stage===19?[0]:[0,1,3]}]}:{}),
          review_id:'company-review',review_url:location.origin+'/ai/reviews/company-review',
          instance:stage===16?importInstance:instance,plan_max_operations:stage===16?100:stage>=19?2:10,
          mcp_requests_per_minute:stage===16?60000:600,review_max_entries:1000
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
    } else if (method === 'tools/call' && params.name === 'review_status' && stage>=19) {
      if(stage>=21) {
        if(stage===21&&concurrentOutcomeSent&&!receiptRefreshFailed) {
          receiptRefreshFailed=true;
          reply({isError:true,structuredContent:{error:'unavailable'}});
          return;
        }
        const progress = stage===21&&concurrentOutcomeSent
          ? {status:'edited_and_saved',saved_rows:[0,1,2,3],links:[{row:3,url:location.origin+'/companies/104'}]}
          : stage===22&&concurrentOutcomeSent
            ? {status:'edited_and_saved',saved_rows:[4],links:[{row:4,url:location.origin+'/companies/105'}]}
            : {status:'open',saved_rows:liveSave?[4]:[]};
        reply({structuredContent:progress});
        return;
      }
      reply({structuredContent:{status:'open',saved_rows:stage===19?[0]:[0,1,3],
        links:[{row:stage===19?0:3,url:location.origin+'/companies/101'}]}});
      if(stage===20&&!recoveredFinishClicked)when('.receipt li:last-child a', () => {
        when('#approve[aria-disabled="false"]', button => {
          recoveredFinishClicked=true;
          const rows=frame.contentDocument.querySelectorAll('.receipt li');
          expect(rows.length===3&&rows[2].querySelector('a')?.pathname==='/companies/101',
            'A saved added row must be restored with its authorised link.');
          button.click();
        });
      });
    } else if (method === 'tools/call' && params.name === 'plan') {
      const [operation] = params.arguments.operations;
      const input = operation.input;
      if(stage===16) {
        const {operations} = params.arguments;
        const edited = input.name==='Edited company';
        expect(JSON.stringify(input.metadata)===JSON.stringify(importRows[Number(input.code.slice(8))-1].metadata),
          'Removing technical editors must not drop or rewrite import metadata.');
        reply({structuredContent:{instance:importInstance,valid:true,
          results:operations.map(({input},index)=>({index,valid:true,preview:{record:input}}))}});
        if(input.code!=='company_1') return;
        when('#approve[aria-disabled="false"]', action => {
          const doc=frame.contentDocument, win=frame.contentWindow;
          if(edited) {
            expect(action.textContent==='Import 425 on Bilibi','An excluded row must not be imported.');
            action.click();
            return;
          }
          expect(action.textContent==='Import 426 on Bilibi','Import must name the count and Bilibi.');
          expect(doc.querySelector('#status').hidden && doc.querySelector('#approve-reason').textContent.startsWith('Saves to '),'A ready import says once what it saves, and where.');
          expect(doc.querySelector('#reviews').hidden || !doc.querySelector('#reviews').textContent.includes('Name: '),'The changes must not repeat what the grid shows.');
          expect(doc.documentElement.dataset.theme==='dark','The frame must honor the host theme.');
          const grid=doc.querySelector('.import-grid');
          expect(grid.rows.length===51 && grid.rows[1].getBoundingClientRect().height<=42 &&
            win.getComputedStyle(grid.rows[1].cells[0]).position==='static',`The desktop grid must be compact and unobstructed: ${grid.rows.length}, ${grid.rows[1].getBoundingClientRect().height}, ${win.getComputedStyle(grid.rows[1].cells[0]).position}, ${win.innerWidth}`);
          expect(!grid.querySelector('textarea') && doc.querySelector('#add').hidden &&
            !grid.querySelector('[aria-label^="Remove entry"]'),'The import must not show raw editors or add/remove-entry clutter.');
          frame.width='390';
          send({method:'ui/notifications/host-context-changed',params:{theme:'light'}});
          when('html[data-theme="light"]', () => {
            expect(win.getComputedStyle(grid.rows[1]).display==='grid' && grid.scrollWidth<=grid.clientWidth &&
              doc.documentElement.scrollWidth<=win.innerWidth,'The phone layout must wrap without horizontal overflow.');
            const field=doc.querySelector('#field-0-name');
            field.focus();
            field.value='Edited company';
            field.dispatchEvent(new win.InputEvent('input',{bubbles:true}));
            expect(action.getAttribute('aria-disabled')==='true','An unchecked edit must disable Import.');
            doc.querySelector('[aria-label="Include entry 2"]').click();
          });
        });
        return;
      }
      if([8,9,11].includes(stage)) {
        const operations=params.arguments.operations;
        const companion=operations[1].input;
        expect(JSON.stringify(input)===JSON.stringify(companyDraft()) &&
          (stage===8 ? companion.title==='' : stage===11 ? !Object.hasOwn(companion,'title') : ['Manager','Director'].includes(companion.title)),
          'Dry run must keep the unchanged Company input and the original optional affiliation title.');
        const results=[{index:0,valid:true,preview:{}},{index:1,valid:true,preview:{}}];
        if(stage!==9) {
          const fields=operations[2].input.fields;
          expect(fields.legal_name===(stage===8||clearing?'':'Old Legal Name'),
            'The linked update must send its legal name inside fields.');
          expect(stage===8 || !Object.hasOwn(fields,'registration_number'),
            'The signed-in card must prune an untouched blank.');
          results.push({index:2,valid:true,preview:{}});
        }
        checkedOperations=JSON.stringify(operations);
        reply({structuredContent:{valid:true,instance,results}});
        const changed=companion.title==='Director';
        when('#approve[aria-disabled="false"]', control => {
          const doc=frame.contentDocument;
          if(stage===11) {
            if(clearing) {control.click();return;}
            const field=doc.querySelector('#field-2-fields-legal_name');
            expect(field?.value==='Old Legal Name','The signed-in Company update must offer a legal-name editor.');
            clearing=true;
            field.value='';
            field.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            return;
          }
          expect(doc.querySelector('#field-0-name')?.tagName==='PRE','The Company step must be read-only.');
          if(stage===8) {
            control.click();
            return;
          }
          const title=doc.querySelector('#field-1-title');
          expect(title?.tagName==='INPUT' && !title.disabled,'The linked affiliation title must remain editable.');
          if(changed) {
            expect(title.value==='Director' && control.getAttribute('aria-disabled')==='false',
              'Editing a companion step while keeping Company unchanged must stay approvable inline.');
            control.click();
          } else {
            title.value='Director';
            title.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          }
        });
        return;
      }
      if(stage>=21) {
        const {operations,review_rows}=params.arguments;
        if(liveSave) {
          expect(!review_rows.includes(4),'A recorded row must stay out of subsequent plans.');
          if(review_rows.includes(3))expect(operations[review_rows.indexOf(3)].input.name==='After edit',
            'The recheck must send the still-selected edit.');
        }
        const submission={rows:review_rows,browser:true,digest:'a'.repeat(64)};
        reply({structuredContent:{valid:true,instance,submission,results:operations.map(({input},index)=>({index,valid:true,preview:{record:{name:input.name},path:'/activities'}}))}});
        if(input.name==='First')when('#approve[aria-disabled="false"]', approve => {
          if(liveSave) {
            const doc=frame.contentDocument;
            expect(doc.querySelector('#include-entry-3').checked &&
              doc.querySelector('#field-3-name').value==='After edit',
              'Live receipt updates must keep unrelated edits selected.');
            expect(JSON.stringify(review_rows)==='[0,1]','The first remaining batch must stay selected.');
            result.textContent='PASS: saved-query, Company JSON and responsive import review';
            return;
          }
          if(objectsEntered) {liveSave=stage===23;approve.click();return;}
          objectsEntered=true;
          const doc=frame.contentDocument;
          const field=doc.querySelector('#field-3-name');
          field.value='After edit';
          field.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          doc.querySelector('#include-entry-4').click();
        });
        return;
      }
      if(stage>=19) {
        const operations=params.arguments.operations;
        expect(stage===19&&operations.length===2 && operations[0].input.name==='Batch One',
          'Committed batches must not be re-planned.');
        reply({structuredContent:{valid:true,instance,results:operations.map((_,index)=>({index,valid:true,preview:{}}))}});
        when('#approve[aria-disabled="false"]', approve => {
          const doc=frame.contentDocument;
          expect(!doc.querySelector('#field-0-name') && doc.querySelector('tr[data-state=done] a')?.pathname==='/companies/101' &&
            doc.querySelector('#include-entry-0')?.disabled &&
            !doc.querySelector('#field-1-name')?.disabled &&
            doc.querySelector('#field-1-name')?.value==='Batch One',
            'Saved batch rows must be read-only while pending rows remain editable.');
          expect(!doc.querySelector('#include-entry-3').checked&&!doc.querySelector('#include-entry-4').checked,
            'Reloading must not reselect edited or excluded opening drafts.');
          expect(doc.querySelector('.receipt li a')?.pathname==='/companies/101',
            'Reopened reviews must restore the saved row link from live status.');
          approve.click();
        });
        return;
      }
      if(stage===18) {
        expect(JSON.stringify(input)===JSON.stringify(companyDraft()),
          'An unsafe JSON integer must not reach planning.');
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{}}]}});
        when('#approve[aria-disabled="false"]', approve => {
          if(objectsEntered) {approve.click();return;}
          const doc=frame.contentDocument;
          const area=doc.querySelector('#field-0-metadata');
          area.closest('details').querySelector('summary').click();
          area.value='{"id":9007199254740992}';
          area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          when('#approve-reason[data-tone="problem"]', () => {
            expect(area.getAttribute('aria-invalid')==='true' &&
              doc.querySelector('#field-0-metadata-error').textContent.includes('9007199254740991'),
              'Unsafe JSON integer must fail inline validation.');
            objectsEntered=true;
            area.value='{"id":9007199254740991}';
            area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          });
        });
        return;
      }
      if(stage===17) {
        if(reasonStage===0) {
          expect(JSON.stringify(input)===JSON.stringify(companyDraft()),'Initial check must keep Company draft.');
          reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
            duplicates_likely:true,duplicate_confirmation_required:true,
            duplicate_candidates:[{id:7,name:'Same Name'},{id:9,name:'Other Match'}]
          }}]}});
          when('#reviews form', form => {
            const area=form.querySelector('textarea');
            area.value=duplicateReason;
            area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            reasonStage=1;
            form.requestSubmit();
          });
        } else if(reasonStage===1) {
          expect(input.create_anyway?.reason===duplicateReason &&
            JSON.stringify(input.create_anyway?.candidate_ids)==='[7,9]',
            'Submitting reason must keep candidate_ids.');
          reply({structuredContent:{valid:false,instance,results:[{index:0,valid:false,
            error:{code:'invalid_input',fields:{create_anyway:['Provide a reason of up to 500 characters.']}}}]}});
          when('#reviews:not(.stale) article form', form => {
            const doc=frame.contentDocument;
            expect(!doc.querySelector('#reviews article button[type="button"]'),
              'A reason-only error must not reset matches with Review matches again.');
            const area=form.querySelector('textarea');
            area.value=correctedReason;
            area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            reasonStage=2;
            form.requestSubmit();
          });
        } else {
          expect(JSON.stringify(input)===JSON.stringify(companyDraft()),
            'Fixing a reason error must preserve the audited candidate_ids.');
          reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
            duplicates_likely:true,duplicate_confirmation_required:false,
            duplicate_candidates:[{id:7,name:'Same Name'},{id:9,name:'Other Match'}],create_anyway:input.create_anyway
          }}]}});
          when('#approve[aria-disabled="false"]', approve => approve.click());
        }
        return;
      }
      if(stage===10) {
        expect(JSON.stringify(input)===JSON.stringify(companyDraft()),'Omitted structured fields must stay absent until entered.');
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{}}]}});
        when('#approve[aria-disabled="false"]', approve => {
          if(objectsEntered) {
            approve.click();
            return;
          }
          const doc=frame.contentDocument;
          const areas=structuredFields.map(key=>doc.querySelector('#field-0-'+key));
          for(const area of areas) {
            const add=area?.closest('details')?.querySelector('summary');
            expect(add?.textContent.startsWith('Add ') && area.value==='','An omitted Company field must offer a blank editor.');
            add.click();
          }
          expect(approve.getAttribute('aria-disabled')==='false','Opening the editors must preserve omission.');
          if(!jsonRecovered) {
            for(const area of areas) {
              area.value='{';
              area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            }
            when('#approve-reason[data-tone="problem"]', ()=>{
              expect(areas.every(area=>area.getAttribute('aria-invalid')==='true'),
                'Incomplete objects must block approval in both editors.');
              areas[0].value='';
              areas[0].dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
              const clear=areas[1].closest('details').querySelector('button');
              expect(clear?.textContent.startsWith('Clear '),'Clear must be available inside the open editor.');
              jsonRecovered=true;
              clear.click();
            });
            return;
          }
          objectsEntered=true;
          areas.forEach((area,index)=>{
            area.value=JSON.stringify(companyInput[structuredFields[index]]);
            area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          });
        });
        return;
      }
      if(stage===15) {
        expect(JSON.stringify(input)===JSON.stringify(companyDraft()),
          'A Company name correction must preserve the accepted override.');
        if(reasonStage===0) {
          reply({structuredContent:{valid:false,instance,results:[{index:0,valid:false,
            error:{code:'invalid_input',fields:{name:['Company name is required.']}}}]}});
          when('#approve-reason[data-tone="problem"]', ()=>{
            const doc=frame.contentDocument;
            expect(!doc.querySelector('#reviews article button'),
              'A Company name refusal must not offer duplicate recovery.');
            const name=doc.querySelector('#field-0-name');
            reasonStage=1;
            name.value=companyInput.name;
            name.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          });
        } else {
          reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
            duplicates_likely:true,duplicate_candidates:[{id:7,name:'Same Name'}],create_anyway:input.create_anyway
          }}]}});
          when('#approve[aria-disabled="false"]', approve=>approve.click());
        }
        return;
      }
      if(stage>=12) {
        const matched=stage!==13&&reasonStage===0;
        if(stage===14&&reasonStage===1) {
          expect(input.create_anyway?.reason===duplicateReason,'The submitted reason must be checked.');
          reply({structuredContent:{valid:false,instance,results:[{index:0,valid:false,
            error:{code:'invalid_input',fields:{create_anyway:['The matching companies changed.']}}}]}});
          when('#reviews:not(.stale) article button', retry=>{
            reasonStage=2;
            retry.click();
          });
          return;
        }
        if(!matched) expect(JSON.stringify(input)===JSON.stringify(companyDraft()),
          'The final check must keep a supplied override and omit any discarded draft reason.');
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
          duplicates_likely:matched,duplicate_confirmation_required:matched&&stage===14,
          duplicate_candidates:matched?[{id:7,name:'Same Name'}]:[],create_anyway:input.create_anyway
        }}]}});
        when(matched?'#reviews form':'#approve[aria-disabled="false"]', control=>{
          const doc=frame.contentDocument;
          if(!matched) {
            expect(!doc.querySelector('#reviews form'),'A zero-match preview must remove reason entry.');
            control.click();
            return;
          }
          const area=control.querySelector('textarea');
          area.value=duplicateReason;
          area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          expect(doc.querySelector('#approve').getAttribute('aria-disabled')==='true',
            'A pending reason must block approval while matches remain.');
          reasonStage=1;
          if(stage===12)doc.querySelector('#field-0-name').dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
          else control.requestSubmit();
        });
        return;
      }
      if (stage >= 3) {
        expect(JSON.stringify(input) === JSON.stringify(companyDraft()),'Planning dropped literal Company JSON.');
        const changes = structuredFields.filter(field => Object.hasOwn(input,field))
          .map(field => ({field,from:null,to:input[field]}));
        const reasonRequired = stage===5 || (stage===7 && reasonStage!==2);
        reply({structuredContent:{valid:true,instance,results:[{index:0,valid:true,preview:{
          changes,create_anyway:input.create_anyway,duplicates_likely:true,
          duplicate_confirmation_required:reasonRequired,
          duplicate_candidates:stage === 4 ? null : [{id:7,name:'Same Name'},{id:9,name:'Same Name'}]
        }}]}});
        when(reasonRequired || ([6,7].includes(stage)&&reasonStage<2) ? '#reviews:not(.stale) article' : '#approve[aria-disabled="false"]', () => {
          const doc=frame.contentDocument;
          const article=doc.querySelector('#reviews article');
          const approve=doc.querySelector('#approve');
          if([6,7].includes(stage)&&reasonStage<2) {
            const form=article.querySelector('form'), area=form?.querySelector('textarea');
            expect(area,'The signed-in review must offer a duplicate reason.');
            if(reasonStage===0) {
              area.value=duplicateReason;
              area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
              expect(approve.getAttribute('aria-disabled')==='true','Typing a reason must block approval before its dry run.');
              reasonStage=1;
              const name=doc.querySelector('#field-0-name');
              name.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
              return;
            }
            expect(area.value===duplicateReason,'A repeated dry run must preserve the typed reason.');
            reasonStage=2;
            form.requestSubmit();
            return;
          }
          if(stage===6&&reasonStage===2) {
            expect(article.textContent.includes('Companies recorded in history: Same Name (#7)') &&
              article.textContent.includes('Possible duplicates: Same Name (#9)'),
              'Only candidate #7 belongs to the accepted override.');
            const summary=article.querySelector('details summary');
            expect(summary?.textContent==='Edit reason','An accepted reason must be editable in Bilibi.');
            summary.click();
            const form=article.querySelector('details[open] form'), area=form?.querySelector('textarea');
            expect(area?.value===duplicateReason,'Reopening must show the accepted reason.');
            area.value='';
            area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            expect(approve.getAttribute('aria-disabled')==='true','Erasing the accepted reason must block approval.');
            area.value=correctedReason;
            area.dispatchEvent(new frame.contentWindow.InputEvent('input',{bubbles:true}));
            expect(approve.getAttribute('aria-disabled')==='true','A changed reason needs another dry run.');
            reasonStage=3;
            form.requestSubmit();
            return;
          }
          if(![6,7].includes(stage)) {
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
          if(input.create_anyway) expect(article.textContent.includes(input.create_anyway.reason),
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
      if(stage===16) {
        for (const {input} of params.arguments.operations) {
          expect(input.code!=='company_2','An excluded entry reached commit.');
          if(!importCommits) expect(input.name==='Edited company'&&input.metadata.source_customer_codes[0]===1,
            'Import must submit the checked inline edit and the original structured value.');
          importCommits++;
        }
        reply({structuredContent:{instance:importInstance,results:params.arguments.operations.map((_,i)=>({index:i,result:{id:i+1}}))}});
        return;
      }
      if(stage>=21) {
        expect(stage<23&&!concurrentCommitSent,'Checking the receipt must never submit another batch.');
        expect(JSON.stringify(params.arguments.review_rows)==='[0,1]' &&
          JSON.stringify(params.arguments.review_unchanged)==='[2]',
          'Only the later unchanged selected row can resume after the first batch.');
        concurrentCommitSent=true;
        reply({isError:true,structuredContent:{write_outcome:'unknown'}});
        return;
      }
      if(stage>=19) {
        expect(stage===19&&params.arguments.operations.length===2 && params.arguments.operations[0].input.name==='Batch One' &&
          JSON.stringify(params.arguments.review_rows)==='[1,2]',
          'Hydrated partial review must commit only the remaining batch.');
        recoveredCommits++;
        reply({structuredContent:{instance,replayed:true,results:[{index:1,url:location.origin+'/companies/103'}]}});
        return;
      }
      if([8,9,11].includes(stage)) {
        expect(JSON.stringify(params.arguments.operations)===checkedOperations &&
          params.arguments.review_id==='company-review' &&
          JSON.stringify(params.arguments.review_rows)===JSON.stringify(stage===9?[0,1]:[0,1,2]),
          'Commit must use the checked linked payload.');
        reply({structuredContent:{instance,results:params.arguments.operations.map((_,i)=>({index:i,result:{id:i===2?12:i+1}}))}});
        return;
      }
      if(stage===10) {
        expect(JSON.stringify(input)===JSON.stringify(companyInput) && params.arguments.review_id==='company-review',
          'Objects entered in Bilibi must go through the existing reviewed commit.');
        reply({structuredContent:{instance,results:[{index:0,result:{id:1}}]}});
        next();
        return;
      }
      if(stage>=12) {
        expect(JSON.stringify(input)===JSON.stringify(companyDraft()),
          'Commit must preserve an owner-accepted reason and omit an unsubmitted reason.');
        reply({structuredContent:{instance,results:[{index:0,result:{id:1}}]}});
        return;
      }
      if (stage >= 3) {
        expect(JSON.stringify(input) === JSON.stringify(companyDraft()),'Approval dropped literal Company JSON.');
        reply({structuredContent:{instance,results:[{index:0,result:{record:{id:1,...input}}}]}});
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
      reply({structuredContent:{instance,results:[{index:0,result:{id:1}}]}});
      next();
    } else if (method === 'tools/call' && params.name === 'review_outcome' && [8,9,11].includes(stage)) {
      expect(params.arguments.status==='saved' &&
        JSON.stringify(params.arguments.outcome.final_rows)===(stage===9?'[0,1]':'[0,1,2]'),
        'The saved outcome must name the committed linked steps.');
      reply({structuredContent:{status:'saved',saved_rows:stage===9?[0,1]:[0,1,2]}});
      next();
    } else if(method==='tools/call' && params.name==='review_outcome' && stage===16) {
      expect(importCommits===425&&params.arguments.status==='saved','The import must save exactly the included entries.');
      reply({structuredContent:{status:'saved',saved_rows:importRows.map((_,i)=>i).filter(i=>i!==1)}});
      next();
    } else if(method==='tools/call' && params.name==='review_outcome' && [21,22].includes(stage)) {
      expect(JSON.stringify(params.arguments.outcome.submission?.rows)==='[0,1]' &&
        params.arguments.outcome.submission?.digest==='a'.repeat(64),
        'Recovery must identify the checked submission without resending the inputs.');
      expect(params.arguments.status==='uncertain' &&
        JSON.stringify(params.arguments.outcome.final_rows)==='[0,1,2,3]',
        'The card must ask about its original selection after losing the reply.');
      concurrentOutcomeSent=true;
      if(stage===22) {
        reply({isError:true,structuredContent:{error:'unavailable'}});
        when('#update:not([hidden]):not(:disabled)', button => {
          expect(button.textContent==='Check saved entries','An unavailable outcome must offer a status check.');
          button.click();
          when('.receipt li:nth-child(5) a', link => {
            const receipt=link.closest('.receipt');
            expect(receipt.querySelector('p')?.textContent.startsWith('1 of 5') &&
              receipt.querySelector('li:nth-child(1)')?.textContent.includes('Not confirmed') &&
              receipt.querySelector('li:nth-child(1)')?.textContent.includes('First') &&
              receipt.querySelector('li:nth-child(3)')?.textContent.includes('Not attempted') &&
              !frame.contentDocument.querySelector('#reviews article a, #editor input') &&
              link.pathname==='/companies/105',
              'A status check must restore only saved positions and their authorised links.');
            next();
          });
        });
        return;
      }
      reply({structuredContent:{status:'edited_and_saved',saved_rows:[0,1,2,3]}});
    } else if(method==='tools/call' && params.name==='review_outcome' && stage>=19) {
      expect(params.arguments.status==='saved' &&
        JSON.stringify(params.arguments.outcome.final_rows)===(stage===19?'[0,1,2]':'[0,1,3]'),
        'Final outcome must include previously saved and newly saved batches.');
      const status = frame.contentDocument.querySelector('#status');
      expect(status.dataset.tone!=='success',
        'The browser must not report a finished review before the stored outcome is acknowledged.');
      expect(recoveredCommits===1,'Finalizing a recovered review must not repeat a business write.');
      if(stage===19) {
        const rows=frame.contentDocument.querySelectorAll('.receipt li');
        expect(!rows[1].querySelector('a')&&rows[2].querySelector('a')?.pathname==='/companies/103',
          'A sparse replay link must stay with its operation index.');
      }
      if(stage===20) {
        reply({isError:true,structuredContent:{error:'unavailable'}});
        when('#status[data-tone="warning"]', warning=>{
          expect(warning.textContent.includes('entries were saved') &&
            warning.textContent.includes('Do not save the entries again.'),
            'An unconfirmed review must distinguish saved entries from its outcome.');
          expect(frame.contentDocument.querySelector('#approve').textContent==='Finish review',
            'Retried finalisation must offer only confirmation of the saved selection.');
          next();
        });
        return;
      }
      outcomeAcknowledged=true;
      reply({structuredContent:{status:'saved',saved_rows:[0,1,2]}});
    } else if (method==='ui/update-model-context' && stage>=19) {
      const message=params.content?.[0]?.text;
      if(stage===21) {
        expect(message==='Check saved rows before proposing another write.' &&
          params.structuredContent?.summary?.states?.done===4,
          'The assistant must get the saved row count without a claim that the local submission succeeded.');
        reply({});
        when('#update:not([hidden]):not(:disabled)', button => {
          const doc=frame.contentDocument;
          const receipt=doc.querySelector('.receipt');
          expect(doc.querySelector('#status').textContent==='Check the receipt for saved entries.' &&
            receipt.querySelector('p')?.textContent.startsWith('4 of 5') &&
            !doc.querySelector('#field-3-name') && !receipt.textContent.includes('After edit'),
            'The card must report saved positions without presenting another tab’s save as the local edit.');
          expect(button.textContent==='Check saved entries' && !receipt.querySelector('a'),
            'A failed link refresh must leave confirmed positions and a read-only retry.');
          button.click();
          when('.receipt li:nth-child(4) a', link => {
            expect(link.pathname==='/companies/104' && link.textContent.includes('saved record'),
              'The read-only retry must restore the authorised link to the saved record.');
            next();
          });
        });
        return;
      }
      if(message?.startsWith('Review complete')) {
        expect(stage===19&&outcomeAcknowledged,'The assistant must not receive a completion message before the stored outcome.');
        const doc=frame.contentDocument;
        expect(doc.querySelector('#status[data-tone="success"]')?.textContent==='3 of 5 entries saved.' &&
          !doc.querySelector('.receipt p') && doc.querySelectorAll('.receipt li .badge').length===5,
          'A mixed save must show the count once and keep each row outcome.');
        reply({});
        next();
        return;
      }
      reply({});
    } else if(method==='tools/call' && params.name==='review_outcome' && stage>=12) {
      expect(JSON.stringify(params.arguments.outcome.final_rows)==='[0]',
        'The outcome must name the saved row.');
      reply({structuredContent:{status:'saved',saved_rows:[0]}});
      when('#status[data-tone="success"]', status=>{
        expect(status.textContent==='1 entry saved.' &&
          !/saved/i.test(frame.contentDocument.querySelector('#reviews').textContent),
          'A single save must have just one confirmation.');
        next();
      });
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
             f"--user-data-dir={profile}", "--dump-dom", "--virtual-time-budget=20000", origin],
            text=True, capture_output=True, timeout=40, check=True,
        )
    expected = '<output id="result">PASS: saved-query, Company JSON and responsive import review</output>'
    if expected not in run.stdout:
        raise SystemExit(run.stdout.partition('<output id="result">')[2].partition("</output>")[0]
                         or run.stderr)
    print("PASS: saved-query, Company JSON and responsive import review")
