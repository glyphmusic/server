'use strict';
const fs = require('node:fs');
const path = require('node:path');
const {spawnSync} = require('node:child_process');
const pkg = require('../package.json');
const ui = require('./ui.cjs');
function wrangler(args,{capture=false}={}) {
  let command='npx', prefix=[];
  if(process.platform==='win32') {
    const roots=[path.dirname(process.execPath),...(process.env.PATH||'').split(path.delimiter)];
    const candidates=roots.map(root=>path.join(root,'node_modules/npm/bin/npx-cli.js'));
    if(process.env.npm_execpath) candidates.unshift(path.join(path.dirname(process.env.npm_execpath),'npx-cli.js'));
    const script=candidates.find(file=>fs.existsSync(file));
    if(!script) throw new Error('Cannot locate npx. Install Node.js with npm and reopen your terminal.');
    command=process.execPath;prefix=[script];
  }
  const result=spawnSync(command,[...prefix,'--yes','wrangler@4',...args],{
    stdio:capture?['inherit','pipe','inherit']:'inherit',encoding:'utf8',maxBuffer:4*1024*1024
  });
  if(result.error) throw result.error;
  if(result.status!==0) throw new Error(`Wrangler ${args.slice(0,2).join(' ')} failed. Your configuration/resources were retained; fix the reported error and rerun.`);
  if(capture) {process.stdout.write(result.stdout);return result.stdout;}
  return '';
}
function template(name,origin) {
  if(!/^[a-z][a-z0-9-]{2,47}$/.test(name)) throw new Error('Worker name: 3–48 lowercase letters, digits or hyphens; start with a letter.');
  if(origin) {const u=new URL(origin);if(u.protocol!=='https:' || u.username || u.password || u.pathname!=='/' || u.search || u.hash) throw new Error('Use a public HTTPS origin without a path or credentials.');origin=u.origin;}
  return {name,main:'.glyph/worker/index.js',compatibility_date:'2025-01-01',workers_dev:true,
    ...(origin && !new URL(origin).hostname.endsWith('.workers.dev')?{routes:[{pattern:new URL(origin).hostname,custom_domain:true}]}:{}),
    vars:{RATE_LIMIT_PER_MIN:'60',...(origin?{PUBLIC_ORIGIN:origin}:{})},
    triggers:{crons:['* * * * *']}};
}
function copyPayload(dir) {
  const source=path.resolve(__dirname,'../worker');
  if(!fs.existsSync(path.join(source,'index_bg.wasm'))) throw new Error('Prebuilt Worker missing. Install an official npm release or run the repository prepack build.');
  const output=path.join(dir,'.glyph');fs.mkdirSync(output,{recursive:true});
  fs.cpSync(source,path.join(output,'worker'),{recursive:true});
}
function readConfig(file) {
  try{return JSON.parse(fs.readFileSync(file,'utf8'));}catch {throw new Error(`Cannot read generated JSON config ${file}; use a valid wrangler.json.`);}
}
async function setup({dir=path.resolve('glyph-cloudflare'),question,run=wrangler}={}) {
  const config=path.join(dir,'wrangler.json');
  const existing=fs.existsSync(config)?readConfig(config):null;
  const name=existing?.name || (await question('Worker name [glyph-api]: ')).trim() || 'glyph-api';
  const origin=existing?.vars?.PUBLIC_ORIGIN || (await question('Public HTTPS origin (Enter: detect workers.dev after deployment): ')).trim();
  const data=existing || template(name,origin);
  const r2=!existing && /^y(es)?$/i.test((await question('Enable R2 audio/image storage? Requires R2 enabled in YOUR Cloudflare account [y/N]: ')).trim());
  console.log(`This creates a Worker and D1 database in YOUR Cloudflare account, writes ${config}, and deploys Glyph ${pkg.version}.`);
  if(!/^y(es)?$/i.test((await question('Continue? [y/N]: ')).trim())) return;
  // Release terminal input before Wrangler's own login and secret prompts.
  question.close?.();
  fs.mkdirSync(dir,{recursive:true});copyPayload(dir);
  if(!existing) fs.writeFileSync(config,JSON.stringify(data,null,2)+'\n',{flag:'wx'});
  const gitignore=path.join(dir,'.gitignore');
  if(!fs.existsSync(gitignore)) fs.writeFileSync(gitignore,'.glyph/\n.wrangler/\n.dev.vars\n.env\n');
  const common=['--config',config];
  run(['login',...common]);
  if(!readConfig(config).d1_databases?.some(db=>db.binding==='GLYPH_DB')) {
    run(['d1','create',`${name}-accounts`,'--binding','GLYPH_DB','--update-config',...common]);
  }
  const current=readConfig(config);
  const db=current.d1_databases?.find(db=>db.binding==='GLYPH_DB');
  if(!db?.database_id) throw new Error('Wrangler did not bind GLYPH_DB; add the reported database ID to wrangler.json and rerun.');
  db.migrations_dir='.glyph/worker/migrations';
  fs.writeFileSync(config,JSON.stringify(current,null,2)+'\n');
  if(r2) run(['r2','bucket','create',`${name}-media`,'--binding','GLYPH_COVERS','--update-config',...common]);
  // Existing command prompts without echo and computes Argon2 locally; no
  // plaintext admin password is persisted in the deployment project.
  const binary=await require('./install.cjs').install();
  const hashed=spawnSync(binary,['hash-password'],{stdio:['inherit','pipe','inherit'],encoding:'utf8'});
  if(hashed.status!==0 || !hashed.stdout.trim().startsWith('$argon2')) throw new Error('Admin password hashing failed; rerun setup.');
  const hashFile=path.join(dir,'.glyph',`admin-hash-${require('node:crypto').randomUUID()}.json`);
  let created=false;
  try {
    fs.writeFileSync(hashFile,JSON.stringify({ADMIN_PASSWORD_HASH:hashed.stdout.trim()}),{mode:0o600,flag:'wx'});
    created=true;
    run(['secret','bulk',hashFile,...common]);
  } finally {if(created) fs.rmSync(hashFile,{force:true});}
  await deploy(config,{run});
}
async function deploy(file,{run=wrangler,copy=copyPayload,healthFetch=fetch}={}) {
  file=path.resolve(file);const dir=path.dirname(file);
  copy(dir);
  // Generated projects use the bundled migrations. For existing TOML projects,
  // Wrangler uses the owner's explicitly configured migrations directory.
  if(path.basename(file)==='wrangler.json') {
    const config=readConfig(file);
    const db=config.d1_databases?.find(db=>db.binding==='GLYPH_DB');
    if(db) db.migrations_dir='.glyph/worker/migrations';
    config.main='.glyph/worker/index.js';delete config.build;
    fs.writeFileSync(file,JSON.stringify(config,null,2)+'\n');
  }
  run(['d1','migrations','apply','GLYPH_DB','--remote','--config',file]);
  let output=run(['deploy',path.join(dir,'.glyph/worker/index.js'),'--config',file],{capture:true});
  let config=path.basename(file)==='wrangler.json'?readConfig(file):null;
  let origin=config?.vars?.PUBLIC_ORIGIN;
  if(config && !origin) {
    origin=output.match(/https:\/\/[a-z0-9.-]+\.workers\.dev\b/i)?.[0];
    if(!origin) throw new Error('Deployment completed; set PUBLIC_ORIGIN to its HTTPS URL in wrangler.json and run glyph deploy again to enable accounts.');
    config.vars={...config.vars,PUBLIC_ORIGIN:origin};fs.writeFileSync(file,JSON.stringify(config,null,2)+'\n');
    run(['deploy',path.join(dir,'.glyph/worker/index.js'),'--config',file]);
  }
  if(origin) {
    const response=await healthFetch(`${origin}/v1/health`,{signal:AbortSignal.timeout(15000)});
    const health=await response.json();
    if(!response.ok || health.server_version!==pkg.version) throw new Error(`Deployed, but running version ${health.server_version||'unknown'} does not match ${pkg.version}; verify before retrying.`);
    if(config?.d1_databases?.some(db=>db.binding==='GLYPH_DB') && !health.accounts) throw new Error('Deployed, but accounts are unavailable. Check PUBLIC_ORIGIN and GLYPH_DB before using this instance.');
    console.log(`${ui.good(`Glyph ${health.server_version} is live.`)} ${origin}\n${ui.hint(`Next: \`glyph login ${origin}\``)}`);
  } else console.log(`${ui.good('Deployment finished.')} ${ui.hint('Check your public URL with `glyph version server --server <url>`')}`);
}
// Options of a deployed Worker. Plain values live in wrangler.json `vars`
// (applied by the next `glyph deploy`); secrets go to Cloudflare directly.
const VARS={
  RATE_LIMIT_PER_MIN:{help:'anonymous requests per minute and IP (default 60)',check:v=>/^\d{1,6}$/.test(v)},
  YOUTUBE_DAILY_BUDGET_UNITS:{help:'YouTube Data API units per day (default 9000)',check:v=>/^\d{1,9}$/.test(v)},
  REQUIRE_ACCOUNT:{help:'true = only signed-in apps may use the API',check:v=>/^(true|false)$/.test(v)},
  ACCOUNT_MAX_MB:{help:'space per account in MB: synced data and pictures (1-10000, default 50)',check:v=>/^\d{1,5}$/.test(v) && Number(v)>=1 && Number(v)<=10000},
  MAX_ACCOUNTS:{help:'maximum total accounts allowed on this server (0 = no limit)',check:v=>/^\d{1,7}$/.test(v) && Number(v)<=1000000},
  MIN_APP_VERSION:{help:'oldest Glyph app version still accepted (e.g. 0.13.0)',check:v=>/^v?\d+(\.\d+){0,2}([+-][0-9A-Za-z.-]+)?$/.test(v) && v.length<=32},
  PUBLIC_ORIGIN:{help:'HTTPS origin of this Worker; accounts and passkeys are bound to it',check:v=>httpsOrigin(v)},
  SHARE_ORIGIN:{help:'origin of short /p/ links (its domain must route /p/* here)',check:v=>httpsOrigin(v)},
  SERVICE_DOMAIN:{help:'service domain for links, docs and product hosts (default glyph.my)',check:v=>/^[a-z0-9][a-z0-9.-]{0,252}$/i.test(v)},
  YTDLP_SERVICE_URL:{help:'HTTPS URL of your companion (YouTube); pair with secret YTDLP_SERVICE_TOKEN',check:v=>httpsOrigin(v)},
};
const SECRETS={
  YOUTUBE_API_KEY:'YouTube Data API key (playlist import)',
  JAMENDO_CLIENT_ID:'Jamendo client ID',
  SOUNDCLOUD_CLIENT_ID:'SoundCloud client ID',
  SOUNDCLOUD_CLIENT_SECRET:'SoundCloud client secret',
  SPOTIFY_CLIENT_ID:'Spotify client ID (playlist import)',
  SPOTIFY_CLIENT_SECRET:'Spotify client secret',
  LASTFM_API_KEY:'Last.fm API key (radio, similar artists)',
  YTDLP_SERVICE_TOKEN:'companion token for search and audio, 32+ characters (the Worker signs requests with it)',
  COMPANION_ADMIN_TOKEN:'second companion token for status and updates, 32+ characters',
  COMPANION_ACCESS_CLIENT_ID:'Cloudflare Access service token ID in front of the companion (optional)',
  COMPANION_ACCESS_CLIENT_SECRET:'Cloudflare Access service token secret (optional)',
  GLYPH_SERVER_BEARER:'shared bearer every app must send (private server)',
};
function httpsOrigin(v) {
  try {const u=new URL(v);return u.protocol==='https:' && !u.username && !u.password && u.pathname==='/' && !u.search && !u.hash && u.origin===v;}
  catch {return false;}
}
function writeConfig(file,config) {fs.writeFileSync(file,JSON.stringify(config,null,2)+'\n');}
const BEARER_WARNING='Warning: with GLYPH_SERVER_BEARER every request needs the token: the apps, and also the site, docs, /p/ links and jam invites this Worker serves (only /v1/health stays open). Remove it with: npx wrangler secret delete GLYPH_SERVER_BEARER';
const PASSKEY_WARNING='Warning: passkeys registered on the old origin stop working on the new one; password sign-in keeps working.';
function configHelp() {
  const pad=Math.max(...Object.keys({...VARS,...SECRETS}).map(k=>k.length));
  return ['glyph cloudflare list                    values in wrangler.json',
    'glyph cloudflare set <NAME> <value>      change a value, then run glyph deploy',
    'glyph cloudflare unset <NAME>            back to the default, then run glyph deploy',
    'glyph cloudflare secret <NAME>           store a secret in Cloudflare (asked without echo, applies at once)',
    'glyph cloudflare domain <host>           serve on your own domain (custom domain + PUBLIC_ORIGIN)',
    'All take [--config wrangler.json]. Runtime limits (rate, accounts, companion, MCP) also change live:',
    '  glyph config set rate_limit_per_min 120 --server https://your.worker',
    'glyph config list|set|unset --worker-config wrangler.json is the same as glyph cloudflare list|set|unset.',
    '','Values:',...Object.entries(VARS).map(([k,v])=>`  ${k.padEnd(pad)}  ${v.help}`),
    '','Secrets:',...Object.entries(SECRETS).map(([k,v])=>`  ${k.padEnd(pad)}  ${v}`)].join('\n');
}
function configure(file,action,name,value,{run=wrangler,log=console.log,json=false,dryRun=false}={}) {
  file=path.resolve(file);
  if(!fs.existsSync(file)) throw new Error(`${file} not found; run glyph setup cloudflare first or pass --config.`);
  if(path.extname(file)!=='.json') throw new Error('Only generated wrangler.json projects can be changed here; edit TOML projects by hand.');
  const config=readConfig(file);config.vars=config.vars||{};
  const key=String(name||'').toUpperCase();
  const warnings=[];
  const warn=message=>json?warnings.push(message):log(ui.warn(message));
  const save=(key,previous)=>{
    if(!dryRun) writeConfig(file,config);
    if(json) log(JSON.stringify({path:file,key,previous:previous??null,value:config.vars[key]??null,dry_run:dryRun,warnings}));
    else if(dryRun) log(`${ui.warn('Dry run.')} Would change ${key} from ${previous??'(default)'} to ${config.vars[key]??'(default)'} in ${file}.`);
    else log(`${key} ${action==='unset'?'removed':'= '+config.vars[key]} in ${file}. ${ui.hint(`Run \`glyph deploy --config ${file}\` to apply.`)}`);
  };
  if(action==='get') {
    if(!VARS[key]) throw new Error('Unknown Worker setting. See glyph cloudflare --help.');
    log(json?JSON.stringify({key,value:config.vars[key]??null,help:VARS[key].help}):config.vars[key]??'(default)');
    return;
  }
  if(action==='list') {
    if(json) {
      const settings=Object.entries(VARS).map(([key,v])=>({key,value:config.vars[key]??null,help:v.help}));
      const domains=(config.routes||[]).filter(r=>r.custom_domain).map(r=>r.pattern);
      log(JSON.stringify({path:file,settings,domains}));
      return;
    }
    for(const [k,v] of Object.entries(VARS)) log(`${k} = ${config.vars[k]===undefined?ui.muted('(default)'):ui.accent(config.vars[k])}\n    ${ui.muted(v.help)}`);
    const custom=Object.keys(config.vars).filter(k=>!VARS[k]);
    if(custom.length) log(`other vars: ${custom.join(', ')}`);
    log(`custom domain: ${(config.routes||[]).filter(r=>r.custom_domain).map(r=>r.pattern).join(', ')||'none (workers.dev)'}`);
    log(`Secrets are not readable; list their names with: npx wrangler secret list --config ${file}`);
    return;
  }
  if(action==='set' || action==='unset') {
    const previous=config.vars[key];
    if(!VARS[key]) throw new Error(`Unknown value ${name||''}. ${SECRETS[key]?`${key} is a secret: glyph cloudflare secret ${key}`:'See glyph cloudflare --help.'}`);
    if(action==='set') {
      const v=String(value??'').trim().replace(/\/$/,'');
      if(!VARS[key].check(v)) throw new Error(`${key}: invalid value. ${VARS[key].help}`);
      if(key==='PUBLIC_ORIGIN' && previous && previous!==v) warn(PASSKEY_WARNING);
      config.vars[key]=v;
    } else delete config.vars[key];
    save(key,previous);
    return;
  }
  if(action==='secret') {
    if(!SECRETS[key]) throw new Error(`Unknown secret ${name||''}. ${VARS[key]?`${key} is a plain value: glyph cloudflare set ${key} <value>`:'See glyph cloudflare --help.'}`);
    if(key==='GLYPH_SERVER_BEARER') warn(BEARER_WARNING);
    if(dryRun) {
      log(json?JSON.stringify({key,dry_run:true,warnings}):`${ui.warn('Dry run.')} Would store ${key} in Cloudflare.`);
      return;
    }
    if(json) throw new Error('Interactive secret entry requires text mode. Drop --json.');
    run(['secret','put',key,'--config',file]);
    log(`${ui.good(`Stored ${key} in Cloudflare.`)} ${ui.muted('The Worker uses it right away.')}`);
    return;
  }
  if(action==='domain') {
    const host=String(name||'').trim().toLowerCase();
    if(!/^(?=.{4,253}$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$/.test(host)) throw new Error('Use a hostname like glyph.example.com (no scheme or path); its zone must be on your Cloudflare account.');
    const origin=`https://${host}`;
    const previous=config.vars.PUBLIC_ORIGIN;
    if(previous && previous!==origin) warn(PASSKEY_WARNING);
    config.routes=[...(config.routes||[]).filter(r=>!r.custom_domain),{pattern:host,custom_domain:true}];
    config.vars.PUBLIC_ORIGIN=origin;
    save('PUBLIC_ORIGIN',previous);
    return;
  }
  throw new Error('Usage:\n'+configHelp());
}
module.exports={wrangler,template,setup,deploy,copyPayload,configure,configHelp,VARS,SECRETS};
