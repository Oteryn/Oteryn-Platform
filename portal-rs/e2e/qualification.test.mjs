import assert from 'node:assert/strict';
import {execFileSync, spawnSync} from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {test} from 'node:test';
import {projects, routeTitle, sectionTitle} from './qualification-coverage.mjs';

const source = new URL('./', import.meta.url);
const root = new URL('../', source);

test('inventory CLI regenerates tuple registrations and optional-path registrations', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-inventory-'));
  try {
    const e2e = path.join(directory, 'e2e');
    fs.mkdirSync(e2e);
    fs.copyFileSync(new URL('inventory.py', source), path.join(e2e, 'inventory.py'));
    for (const crate of ['identity', 'atlas', 'playerdata', 'wiki']) {
      const crateSource = path.join('crates', crate, 'src');
      fs.mkdirSync(path.join(directory, crateSource), {recursive:true});
      const file = path.join(crateSource, 'navigation.rs');
      fs.copyFileSync(new URL(file, root), path.join(directory, file));
    }
    fs.mkdirSync(path.join(directory, 'bin/oteryn-portal/src'), {recursive:true});
    fs.copyFileSync(new URL('bin/oteryn-portal/src/main.rs',root), path.join(directory,'bin/oteryn-portal/src/main.rs'));
    execFileSync('python3', ['e2e/inventory.py'], {cwd:directory});
    const {sections} = JSON.parse(fs.readFileSync(path.join(e2e,'inventory.json')));
    const entries = new Map(sections.map(row => [row.section, row]));
    for (const [id, expected] of [
      ['account-closure', 'account/privacy/delete'],
      ['account-remembered-devices', 'mfa#remembered-devices'],
      ['account-export', 'account/privacy/export?start=true'],
      ['account-export-confirmation', 'account/privacy/export'],
      ['atlas-bestiary', 'atlas/bestiary'],
      ['account-dashboard', 'account/dashboard'],
      ['item-journal', 'account/journal/items'],
      ['player-journal', 'account/journal'],
      ['weekly-notes', 'account/journal/reports/weekly-note'],
      ['wiki-places', 'wiki/places'],
    ]) {
      assert.equal(entries.get(id)?.path, expected, id);
    }
    assert.equal(entries.get('account-closure').label, 'shell-account-closure');
    assert.equal(sections.length, entries.size);
  } finally {
    fs.rmSync(directory, {recursive:true, force:true});
  }
});

test('summarizer CLI rejects stale routes, missing methods, forms, actors, profiles and registry cases', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-qualification-'));
  try {
    const portal = path.join(directory,'portal-rs');
    const e2e = path.join(portal,'e2e');
    const code = path.join(portal,'crates/playerdata/src');
    const bin = path.join(portal,'bin/oteryn-portal/src');
    for (const dir of [e2e,code,bin]) fs.mkdirSync(dir,{recursive:true});
    execFileSync('git',['init','-q'],{cwd:directory});
    execFileSync('git',['-c','user.name=Fixture','-c','user.email=fixture@example.invalid',
      'commit','--allow-empty','-qm','fixture'],{cwd:directory});
    for (const script of ['inventory.py','summarize.mjs','qualification-coverage.mjs']) {
      fs.copyFileSync(new URL(script,source),path.join(e2e,script));
    }
    fs.writeFileSync(path.join(bin,'main.rs'),'oteryn_playerdata::navigation::register(&mut navigation);');
    const route = '/{lang}/account/journal';
    const email = '/{lang}/account/journal/reports/email';
    const journal = `Router::new().route("${route}", get(show).post(save)).route("${email}", post(preference))`;
    const codePath = path.join(code,'web.rs');
    fs.writeFileSync(codePath,journal);
    fs.writeFileSync(path.join(code,'navigation.rs'),
      'registry.section(true, "player-journal", "shell-player-journal", "account/journal", Group::Account, false);');
    execFileSync('python3',['e2e/inventory.py'],{cwd:portal});

    const get = {crate:'playerdata', route, method:'GET', actor:'player', status:200, profile:'local'};
    const post = {...get, method:'POST', status:403};
    const optIn = {...post,route:email};
    const off = {...optIn,profile:'feature-off'};
    const nav = {section:'player-journal', path:'account/journal', actor:'player', profile:'local'};
    const form = {method:'POST',action:route,actor:'player',profile:'local',status:403};
    const expectations = [get,post,optIn,off].map(row => ({...row,reason:'fixture'}));

    const attachment = (name,value) => ({name,body:Buffer.from(JSON.stringify(value)).toString('base64')});
    const spec = (file,title,attachments) => ({file,title,tests:projects.map(({name}) => ({
      projectName:name,expectedStatus:'passed',results:[{status:'passed',duration:1,attachments}],
    }))});
    const result = {
      config:{projects},
      suites:[{specs:[
        ...expectations.map(row=>spec('specs/routes.spec.mjs',routeTitle(row),[
          attachment('route-coverage',row), ...(row.method==='GET'?[attachment('form-csrf',form)]:[]),
        ])),
        spec('specs/navigation.spec.mjs',sectionTitle(nav),[attachment('registry-coverage',nav)]),
        // Include passing legacy titles to expose the old path-only PASS.
        spec('specs/routes.spec.mjs',`route playerdata ${route}`,[]),
        spec('specs/routes.spec.mjs',`route playerdata ${email}`,[]),
      ]}],
      stats:{duration:1},errors:[],
    };

    function run(expected, report = result) {
      fs.writeFileSync(path.join(e2e,'route-expectations.json'),JSON.stringify(expected));
      fs.writeFileSync(path.join(e2e,'results.json'),JSON.stringify(report));
      return spawnSync(process.execPath,['summarize.mjs','results.json'],{cwd:e2e,encoding:'utf8'});
    }
    const passing = run(expectations);
    assert.equal(passing.status,0,passing.stderr || passing.stdout);
    assert.equal(run(expectations.filter(row=>row.route!==route || row.method!=='POST')).status,1);
    assert.equal(run(expectations.filter(row=>row.profile!=='feature-off')).status,1);
    for (const [index, expected] of [[0,form],[1,post],[3,off],[4,nav]]) {
      const report = structuredClone(result);
      const attempt = report.suites[0].specs[index].tests[0].results[0];
      attempt.attachments = index===0 ? attempt.attachments.slice(0,1) :
        [attachment(index===4?'registry-coverage':'route-coverage',{...expected,actor:'anonymous'})];
      assert.equal(run(expectations,report).status,1);
    }
    const withoutRegistry = structuredClone(result);
    withoutRegistry.suites[0].specs.splice(4,1);
    assert.equal(run(expectations,withoutRegistry).status,1);
    const wrongProjects = structuredClone(result);
    wrongProjects.config.projects[0].name = 'unexpected';
    assert.equal(run(expectations,wrongProjects).status,1);
    fs.writeFileSync(codePath,`${journal}.route("/missed", get(missed))`);
    assert.match(run(expectations).stderr,/inventory is stale/);
    execFileSync('python3',['e2e/inventory.py'],{cwd:portal});
    assert.equal(run(expectations).status,1);
    const generated = JSON.parse(fs.readFileSync(path.join(e2e,'qualification.json')));
    assert.equal(generated.routes.find(row=>row.route==='/missed').result,'UNCOVERED');
  } finally {
    fs.rmSync(directory,{recursive:true,force:true});
  }
});
