import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

const usage = 'node scripts/scratch-cargo.mjs -p NAME [-p NAME ...] [--dry-run]';
function stop(message) {
  console.error(message);
  process.exit(2);
}

const args = process.argv.slice(2);
if (args.includes('--help')) {
  console.log(usage + '\nCRUNCH_SCRATCH 配下で cargo check → cargo test。--dry-run は予定のみ表示。');
  process.exit(0);
}
const names = new Set();
let dry = false;
while (args.length) {
  const arg = args.shift();
  if (arg === '--dry-run') dry = true;
  else if (arg === '-p' && /^[\p{L}\p{N}_][\p{L}\p{N}_-]*$/u.test(args[0] ?? '')) names.add(args.shift());
  else stop(usage);
}
if (!names.size) stop(usage);

const scratch = process.env.CRUNCH_SCRATCH;
if (!scratch?.trim() || !path.isAbsolute(scratch) || !fs.statSync(scratch, {throwIfNoEntry:false})?.isDirectory())
  stop('CRUNCH_SCRATCH に既存のフォルダの絶対パスが必要です');
const root = fs.realpathSync(scratch);
const rel = path.relative(fs.realpathSync('.'), root);
if (!path.isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + path.sep))
  stop('CRUNCH_SCRATCH は作業ツリーの外に置いてください');

const dir = dry ? root : fs.mkdtempSync(path.join(root, 'cargo-'));
const env = { ...process.env, TEMP: dir, TMP: dir, TMPDIR: dir,
  CARGO_TARGET_DIR: path.join(dir, 'target') };
const rows = Array.from(names, crate => ({crate, check:'SKIP', test:'SKIP', firstError:'', log:''}));
if (!dry) console.log(dir);
for (const phase of ['check', 'test']) {
  for (const [i, row] of rows.entries()) {
    if (!dry && phase === 'test' && row.check !== 0) continue;
    const command = [phase, '-p', row.crate, '--locked', '--color', 'never'];
    console.log('cargo', ...command);
    if (dry) continue;
    const file = path.join(dir, (i+1) + '-' + row.crate + '-' + phase + '.log');
    const fd = fs.openSync(file, 'w');
    const result = spawnSync('cargo', command, {env, stdio:['ignore',fd,fd]});
    fs.closeSync(fd);
    row[phase] = result.status ?? result.signal ?? 'START_FAILED';
    if (row[phase] !== 0) {
      process.exitCode = 1;
      const lines = fs.readFileSync(file, 'utf8').split(/\r?\n/);
      row.firstError = result.error?.message ||
        lines.find(line => /^\s*error(?:\[.+?\])?:|panicked at|^test .* \.\.\. FAILED/i.test(line)) ||
        lines.find(line => line.trim()) || String(row[phase]);
      row.log = file;
    }
    fs.appendFileSync(file, '\n' + JSON.stringify(row) + '\n');
    fs.writeFileSync(path.join(dir, 'summary.json'), JSON.stringify(rows, null, 2));
  }
}
if (!dry) console.table(rows.map(({log, ...row}) => row));
