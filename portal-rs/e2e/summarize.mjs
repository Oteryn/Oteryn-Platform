import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import {execFileSync} from 'node:child_process';
const root=path.resolve(import.meta.dirname,'..');
const raw=JSON.parse(fs.readFileSync(process.argv[2]||new URL('./test-results/results.json',import.meta.url),'utf8'));
const inventory=JSON.parse(fs.readFileSync(new URL('./inventory.json',import.meta.url),'utf8'));
const expectations=JSON.parse(fs.readFileSync(new URL('./route-expectations.json',import.meta.url),'utf8'));
const cases=[];
const routeResponses=new Map();
function walk(suites) {
 for (const suite of suites) {
  for (const spec of suite.specs ?? []) for (const test of spec.tests ?? []) {
   const result=test.results.at(-1);
   const executed={case:spec.title,spec:spec.file,project:test.projectName,expected:test.expectedStatus,status:result?.status||'not-run',attempts:test.results.length,durationMs:test.results.reduce((n,r)=>n+r.duration,0)};
   cases.push(executed);
   const attachments=result?.attachments?.filter(item=>item.name==='journey-route-responses' && item.body);
   if (attachments?.length) routeResponses.set(executed, attachments.flatMap(item=>
    JSON.parse(Buffer.from(item.body,'base64').toString())));
  }
  walk(suite.suites ?? []);
 }
}
walk(raw.suites||[]);
const projects=raw.config.projects.map(p=>p.name);
const counts=Object.fromEntries(projects.map(project=>{const set=cases.filter(c=>c.project===project);return [project,{passed:set.filter(c=>c.status==='passed').length,failed:set.filter(c=>!['passed','skipped'].includes(c.status)).length,skipped:set.filter(c=>c.status==='skipped').length,retries:set.reduce((n,c)=>n+Math.max(0,c.attempts-1),0)}];}));
const routes=inventory.routes.map(row=>{
 const witnesses=expectations.filter(e=>e.crate===row.crate&&e.route===row.route);
 const checks=witnesses.flatMap(({additionalChecks,...witness})=>
  [witness,...(additionalChecks ?? [])].map(check=>({
   case:witness.case??`route ${row.crate} ${row.route}`,spec:witness.spec??'specs/routes.spec.mjs',
   actor:check.actor??witness.actor,method:check.method,status:check.status,reason:check.reason,
   outcome:check.outcome??(check.status>=400?'refusal':check.method==='GET'?'read':'accepted response'),
   ...(witness.spec&&check.redirect&&{redirect:check.redirect}),
   ...(!witness.spec&&{generic:true}),
  })));
 const missingMethods=row.methods.filter(method=>!checks.some(check=>check.method===method));
 const passed=projects.length>0 && checks.length>0 && !missingMethods.length && checks.every(check=>
  projects.every(project=>{
   const matches=cases.filter(c=>c.project===project&&c.case===check.case&&c.spec===check.spec);
   const [executed]=matches;
   return matches.length===1 && executed.expected==='passed' && executed.status==='passed' && executed.attempts===1
    && (check.generic || routeResponses.get(executed)?.some(([route,method,status,redirect])=>
     route===row.route && method===check.method && status===check.status && (!check.redirect || check.redirect===redirect)));
  }));
 return {...row,checks,missingMethods,result:passed?(row.notApplicable?'NOT_APPLICABLE':'PASS'):'UNCOVERED'};
});
const sections=inventory.sections.map(row=>({...row,result:projects.every(project=>cases.some(c=>c.project===project&&c.case===`registry ${row.section}: destination and shared shell`&&c.status==='passed'&&c.attempts===1))?'PASS':'UNCOVERED'}));
const files=execFileSync('git',['ls-files','--cached','--others','--exclude-standard','portal-rs'],{cwd:path.dirname(root),encoding:'utf8'}).trim().split('\n').filter(f=>!['portal-rs/e2e/REPORT.md','portal-rs/e2e/qualification.json','portal-rs/e2e/COVERAGE.md'].includes(f)).sort();
const hash=crypto.createHash('sha256');
for(const file of files){hash.update(file);hash.update('\0');hash.update(fs.readFileSync(path.join(path.dirname(root),file)));hash.update('\0');}
const qualification={schemaVersion:3,testedHead:execFileSync('git',['rev-parse','HEAD'],{cwd:root,encoding:'utf8'}).trim(),sourceTreeSha256:hash.digest('hex'),sourceTreeExcludes:['e2e/REPORT.md','e2e/qualification.json','e2e/COVERAGE.md'],startedAt:raw.stats.startTime,durationMs:raw.stats.duration,projects:counts,coverage:{routes:routes.length,covered:routes.filter(r=>r.result==='PASS').length,notApplicable:routes.filter(r=>r.result==='NOT_APPLICABLE').length,uncovered:routes.filter(r=>r.result==='UNCOVERED').length,sections:sections.length,sectionsCovered:sections.filter(r=>r.result==='PASS').length},cases,routes,sections};
qualification.runnerErrors=raw.errors?.length||0;
qualification.status=projects.length===4&&cases.length>0&&cases.every(c=>c.expected==='passed'&&c.status==='passed'&&c.attempts===1)&&!qualification.runnerErrors&&!qualification.coverage.uncovered&&qualification.coverage.sectionsCovered===sections.length?'PASS':'FAIL';
fs.writeFileSync(new URL('./qualification.json',import.meta.url),JSON.stringify(qualification,null,2)+'\n');
const lines=['# Portal route and navigation coverage','','Generated by `python3 e2e/inventory.py` followed by `node e2e/summarize.mjs` on the executed Playwright JSON report. `{lang}` expands to both pl and en; every row must pass in all four locale/viewport projects with one attempt. The route table includes explicit unprefixed aliases. Sources and methods are retained in inventory.json. Flags list module switches and data gates, including aliases; they are not an assertion that every switch gates every method.','','A missing fixture reference deliberately proves 404/400, not successful data retrieval. Cold Game projections prove their documented 503/no-store refusal. Native APIs, signed webhooks, CSS, images and HTML fragments receive protocol/status checks; full HTML documents additionally receive the shared-shell, framed content, h1, link, focus, overflow and axe checks. These are executed refusals, not skipped tests or fabricated Game results.','','| Route | Module crate | Enabling flags / data gates | Actor | Spec + case | Result |','| --- | --- | --- | --- | --- | --- |'];
for(const row of routes){
 const titles=[...new Set(row.checks.map(check=>`${check.spec} — \`${check.case}\``))].join('<br>');
 const actors=[...new Set(row.checks.map(check=>check.actor))].join(', ');
 const outcomes=row.checks.map(check=>`${check.method} ${check.status} (${check.outcome}); ${row.notApplicable||check.reason}`);
 if(row.missingMethods.length)outcomes.push(`Missing expectations for ${row.missingMethods.join(', ')}`);
 lines.push(`| \`${row.route}\` | ${row.crate} | ${row.flags.join(', ')||'always mounted'} | ${actors} | ${titles} | ${row.result}: ${outcomes.join('<br>')} |`);
}
lines.push('','## Registry and footer sections','','The expected section sequence comes from each module’s navigation.rs and the startup registration order. Each destination case checks its exact group sequence and a single current page; the separate keyboard/touch case opens every group and activates its final link. Footer membership is retained below.','','| Section | Route | Module | Group | Footer | Spec + case | Result |','| --- | --- | --- | --- | --- | --- | --- |');
for(const row of sections)lines.push(`| ${row.section} | \`${row.path}\` | ${row.crate} | ${row.group} | ${row.footer} | navigation.spec.mjs — registry ${row.section}: destination and shared shell | ${row.result} |`);
lines.push('','## Additional actor-to-result proof','','The original identity, account, privacy, wallet, store, Bazaar, league, lifecycle, admin, security and world-read cases remain in the suite. In particular account.spec exercises ticket creation/reply and foreign-owner 404; privacy.spec exercises a foreign character/profile refusal and visibility changes; admin.spec exercises non-staff refusal, mandatory MFA and the privileged-role four-eyes refusal. content.spec publishes bilingual news, events and Wiki articles, exercises revision history and media upload/read/delete, so dynamic templates receive positive browser coverage in addition to missing-reference cases. OAuth additionally exercises consent, missing CSRF, PKCE, single-use grants and refresh rotation.','','Internal mTLS listener routes and unmounted library/test routers are outside the user-facing composed router. They are qualified by their owning Rust contract tests. No private listener is represented as a successful browser page.','','## Totals','',`Routes covered: ${qualification.coverage.covered}; NOT_APPLICABLE: ${qualification.coverage.notApplicable}; uncovered: ${qualification.coverage.uncovered}. Registry sections covered: ${qualification.coverage.sectionsCovered}/${sections.length}.`);
fs.writeFileSync(new URL('./COVERAGE.md',import.meta.url),lines.join('\n')+'\n');
console.log(JSON.stringify({projects:counts,coverage:qualification.coverage},null,2));
if(qualification.status!=='PASS')process.exitCode=1;
