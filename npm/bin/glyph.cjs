#!/usr/bin/env node
'use strict';
const {spawnSync} = require('node:child_process');
const path = require('node:path');
const ui = require('../lib/ui.cjs');
// Same reference the native `glyph --help` ends with.
const DOCS='\nDocs: https://docs.glyph.my/self-hosting/cli\nMarkdown (for AI agents): https://docs.glyph.my/self-hosting/cli.md';
async function main() {
  const raw = process.argv.slice(2);
  const json = raw.includes('--json'), dryRun = raw.includes('--dry-run');
  // Only strip global flags for npm commands. Pass the original argv to Clap.
  const args = raw.filter(arg=>!['--json','--dry-run','--no-color'].includes(arg));
  const help = text => console.log(json ? JSON.stringify({help:text+DOCS}) : text+ui.muted(DOCS));
  const preview = action => console.log(json ? JSON.stringify({dry_run:true,action}) : `${ui.warn('Dry run.')} Would ${action}. Nothing changed.`);
  if(args.length===1 && ['--version','-V'].includes(args[0])) {
    const cli=require('../package.json').version;
    console.log(json ? JSON.stringify({cli,target:require('../lib/install.cjs').target()}) : `glyph ${cli}`);
    return;
  }
  if((args[0]==='update' && ['cli','--help',undefined].includes(args[1]) || args[0]==='self-update') && args.includes('--help')) {
    return help('glyph update [cli] [--check] [--dry-run]\nUpdates the npm CLI package. Running servers are left running.');
  }
  if(['version','check','update'].includes(args[0]) && ['companion','r-dlp'].includes(args[1]) && args.includes('--compose-dir')) {
    if(args.length!==4 || args[2]!=='--compose-dir' || !args[3]) throw new Error('Usage: glyph check|version|update companion|r-dlp --compose-dir /path/to/project');
    if(dryRun && args[0]==='update') return preview(`update the companion in ${args[3]}`);
    if(json) throw new Error('Docker Compose output requires text mode. Drop --json.');
    require('../lib/companion.cjs').manage(args[3],args[0]==='update');return;
  }
  if ((args[0] === 'update' && (!args[1] || ['cli','--check'].includes(args[1]))) || args[0] === 'self-update') {
    const offset=args[1]==='cli'?2:1;
    if(args.slice(offset).some(arg=>arg!=='--check') || args.slice(offset).length>1) throw new Error('Usage: glyph update [cli] [--check]');
    const check = args.includes('--check');
    if(dryRun && !check) return preview('update the global glyph-server npm package');
    if (check) {
      const options = json ? {encoding:'utf8',stdio:['ignore','pipe','pipe']} : {stdio:'inherit'};
      const result = process.platform === 'win32'
        ? spawnSync(process.env.ComSpec || 'cmd.exe',['/d','/s','/c','npm view glyph-server version'],options)
        : spawnSync('npm',['view','glyph-server','version'],options);
      if (result.error) throw result.error;
      if(json) {
        if(result.status!==0) throw new Error('Could not read the latest CLI version from npm.');
        console.log(JSON.stringify({current:require('../package.json').version,latest:result.stdout.trim()}));
        return;
      }
      console.log(`${ui.muted('Installed')}  ${require('../package.json').version}`);
      process.exitCode = result.status ?? 1; return;
    }
    const output = {stdio:json ? ['inherit','ignore','inherit'] : 'inherit'};
    // No native child is running during replacement. Existing servers use
    // their versioned cache copy and keep running until explicitly restarted.
    const result = process.platform === 'win32'
      ? spawnSync(process.env.ComSpec || 'cmd.exe',['/d','/s','/c','npm install --global glyph-server@latest'],output)
      : spawnSync('npm',['install','--global','glyph-server@latest'],output);
    if (result.error) throw result.error;
    if (json && result.status!==0) throw new Error('npm could not update the CLI.');
    if (result.status === 0) {
      const file=await require('../lib/install.cjs').install();
      const verified=spawnSync(file,['--version'],output);
      if(verified.status!==0) throw new Error('npm finished, but the installed CLI could not be verified');
      console.log(json ? JSON.stringify({verified:true}) : `${ui.good('CLI updated.')} ${ui.muted('Running servers and companions keep their version until you restart them.')}`);
    }
    process.exitCode = result.status ?? 1; return;
  }
  if (args[0] === 'setup' && args[1] === 'cloudflare') {
    if(args.includes('--help')) return help('glyph setup cloudflare [--dir project-directory] [--dry-run]\nCreates your own Cloudflare resources and deploys the included Worker.');
    if(args.length!==2 && !(args.length===4 && args[2]==='--dir')) throw new Error('Usage: glyph setup cloudflare [--dir project-directory]');
    if(dryRun) return preview('create Cloudflare resources and deploy the Worker');
    if(json) throw new Error('Interactive Cloudflare setup requires text mode. Drop --json.');
    const readline=require('node:readline/promises').createInterface({input:process.stdin,output:process.stdout});
    const question=text=>readline.question(text); question.close=()=>readline.close();
    try {await require('../lib/cloudflare.cjs').setup({dir:args[3]?path.resolve(args[3]):undefined,question});}
    finally {readline.close();}
    return;
  }
  // `glyph config ... --worker-config wrangler.json`: the Worker's wrangler.json
  // under the same command as server.toml and live settings (--server).
  if (args[0] === 'config' && args.includes('--worker-config')) {
    const rest=args.slice(1);const at=rest.indexOf('--worker-config');
    if(!rest[at+1]) throw new Error('--worker-config needs a path');
    const file=rest[at+1];rest.splice(at,2);
    const [action,name,...value]=rest;
    const length={list:1,get:2,set:3,unset:2}[action];
    if(rest.length!==length) throw new Error('Usage: glyph config list|get <NAME>|set <NAME> <value>|unset <NAME> --worker-config wrangler.json');
    require('../lib/cloudflare.cjs').configure(file,action,name,value[0],{json,dryRun});return;
  }
  if (args[0] === 'cloudflare') {
    const cf=require('../lib/cloudflare.cjs');
    if(args.length<2 || args.includes('--help') || args[1]==='help') return help(cf.configHelp());
    const rest=args.slice(1);const at=rest.indexOf('--config');
    let file=require('node:fs').existsSync('wrangler.json')?'wrangler.json':'glyph-cloudflare/wrangler.json';
    if(at>=0) {if(!rest[at+1]) throw new Error('--config needs a path');file=rest[at+1];rest.splice(at,2);}
    const [action,name,...value]=rest;
    const valid=action==='list'?rest.length===1:action==='set'?Boolean(name)&&value.length===1:['unset','secret','domain'].includes(action)?Boolean(name)&&value.length===0:false;
    if(!valid) throw new Error('Usage:\n'+cf.configHelp());
    cf.configure(file,action,name,value[0],{json,dryRun});return;
  }
  if (args[0] === 'deploy' || (args[0] === 'update' && args[1] === 'server' && args.includes('--worker-config'))) {
    const flag=args[0]==='deploy'?'--config':'--worker-config';
    const index=args.indexOf(flag);
    if(args.includes('--help')) return help('glyph deploy [--config wrangler.json] [--dry-run]\nglyph update server --worker-config wrangler.json');
    const offset=args[0]==='deploy'?1:2;
    if(args.length!==offset && !(args.length===offset+2 && index===offset && args[index+1])) throw new Error(`Usage: glyph deploy --config /path/to/wrangler.json`);
    const fallback=require('node:fs').existsSync('wrangler.json')?'wrangler.json':'glyph-cloudflare/wrangler.json';
    if(dryRun) return preview(`apply migrations and deploy the Worker using ${index>=0 ? args[index+1] : fallback}`);
    if(json) throw new Error('Wrangler deployment requires text mode. Drop --json.');
    await require('../lib/cloudflare.cjs').deploy(args[index+1] && index>=0 ? args[index+1] : fallback);
    return;
  }
  const file = await require('../lib/install.cjs').install();
  const result = spawnSync(file,raw,{stdio:'inherit',env:{...process.env,GLYPH_NPM_MANAGED:'1'}});
  if (result.error) throw result.error;
  process.exitCode = result.status ?? 1;
}
main().catch(error => {
  const code=error.message.startsWith('Usage:') ? 2 : 1;
  if(process.argv.slice(2).includes('--json')) console.log(JSON.stringify({error:{code,kind:code===2?'usage':'error',message:error.message,hint:null}}));
  else console.error(`${ui.bad('error:')} ${error.message}`);
  process.exitCode=code;
});
