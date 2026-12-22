'use strict';
// The same few colors as the native CLI (crates/glyph-server-native/src/ui.rs).
// Only terminals get them; NO_COLOR and --no-color turn them off.
function enabled(stream) {
  return Boolean(stream.isTTY) && !process.env.NO_COLOR && process.env.TERM!=='dumb' && !process.argv.includes('--no-color');
}
const paint=(code,stream=process.stdout)=>text=>enabled(stream)?`\x1b[${code}m${text}\x1b[0m`:String(text);
const title=paint(1),good=paint(32),warn=paint(33),muted=paint(90),accent=paint(95);
const bad=paint(31,process.stderr);
// Commands in backticks stand out, the rest steps back.
const hint=text=>text.split('`').map((part,i)=>part && (i%2?accent(part):muted(part))).join('');
module.exports={title,good,warn,muted,accent,bad,hint};
