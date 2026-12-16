import fs from 'node:fs'
import path from 'node:path'
import { spawn, spawnSync } from 'node:child_process'
import { pathToFileURL } from 'node:url'
import { setTimeout as sleep } from 'node:timers/promises'

const [cmd, leaf, run, label] = process.argv.slice(2)
const help = 'run-focus-lab.mjs check|open LEAF | before LEAF RUN LABEL | after LEAF RUN ok|failed'
const assert = (ok, msg) => { if (!ok) throw Error(msg) }
const real = fs.realpathSync.native
const emit = data => console.log(JSON.stringify(data))

// GetFocus alone would query the helper thread. Read the foreground GUI thread.
function sample(pid = 0, marker = run) {
  const p = spawnSync('python', ['-I','-B','-c',String.raw`
import ctypes as c, ctypes.wintypes as w, sys, json
u = c.WinDLL('user32')
u.GetForegroundWindow.restype = w.HWND
class Info(c.Structure):
    _fields_ = [('size',w.DWORD),('flags',w.DWORD)] + [(k,w.HWND) for k in
        'active focus capture menu move caret'.split()] + [('rect',w.RECT)]
def owner(h):
    pid = w.DWORD()
    tid = u.GetWindowThreadProcessId(w.HWND(h),c.byref(pid))
    return tid,pid.value
target = []
@c.WINFUNCTYPE(w.BOOL,w.HWND,w.LPARAM)
def visit(h,_):
    if owner(h)[1] == int(sys.argv[1]) and u.IsWindowVisible(w.HWND(h)):
        title = c.create_unicode_buffer(512)
        u.GetWindowTextW(w.HWND(h),title,512)
        if sys.argv[2] in title.value:
            target.append(dict(hwnd=h,title=title.value,pid=int(sys.argv[1])))
    return True
if int(sys.argv[1]): u.EnumWindows(visit,0)
fg = u.GetForegroundWindow()
tid,pid = owner(fg)
i = Info()
i.size = c.sizeof(i)
valid = bool(tid and u.GetGUIThreadInfo(tid,c.byref(i)) and fg == u.GetForegroundWindow())
print(json.dumps(dict(fg=fg,pid=pid,focus=i.focus if valid else None,target=target)))
`,String(pid), marker || ''], {encoding:'utf8',windowsHide:true,timeout:5000})
  assert(p.status === 0, p.error?.message || p.stderr || 'snapshot failed')
  return JSON.parse(p.stdout)
}

async function main() {
  if (!cmd || cmd === '--help') return console.log(help)
  const raw = process.env.CRUNCH_SCRATCH
  assert(raw && path.isAbsolute(raw), 'CRUNCH_SCRATCH missing')
  const root = real(raw)
  const rel = path.relative(real('.'),root)
  assert(/^[a-f0-9]{12}$/i.test(leaf) && path.basename(root) === leaf &&
    path.basename(path.dirname(root)) === 'scratch' && path.resolve(raw) === root &&
    (rel.startsWith('..\\') || rel === '..' || path.isAbsolute(rel)), 'unsafe scratch')
  process.env.TEMP = process.env.TMP = root
  if (cmd === 'check') return emit({check:'scratch ok', ...sample(), exitCode:0})
  if (cmd === 'open') {
    const chrome = [process.env.ProgramFiles,process.env['ProgramFiles(x86)'],process.env.LOCALAPPDATA]
      .filter(Boolean).map(d=>path.join(d,'Google/Chrome/Application/chrome.exe')).find(f=>fs.existsSync(f))
    assert(chrome,'Chrome missing')
    const dir = fs.mkdtempSync(path.join(root,'focus-'))
    const id = path.basename(dir)
    const mock = path.join(dir,'mock.html')
    fs.writeFileSync(mock,`<title>` + id + `</title><style>input{width:90%;height:120px;font-size:32px}</style>
<input id="field" placeholder="Focus lab"><p id="log">ready</p>
<script>for(const e of ['click','input']) field.addEventListener(e,()=>document.getElementById('log').append(' '+e))</script>`)
    const before = sample()
    const child = spawn(chrome,['--user-data-dir='+path.join(dir,'profile'),'--no-first-run',
      '--no-default-browser-check','--disable-background-mode','--app='+pathToFileURL(mock).href],
      {stdio:'ignore',cwd:dir,detached:true})
    await new Promise((resolve,reject)=>child.once('spawn',resolve).once('error',reject))
    child.unref()
    let after
    for(let n=0;n<30;n++) {
      await sleep(350)
      after = sample(child.pid,id)
      if(after.target.length) break
    }
    const result = {run:id,before,after,exitCode:after.target.length===1?0:1}
    fs.writeFileSync(path.join(dir,'open.json'),JSON.stringify(result))
    process.exitCode = result.exitCode
    return emit(result)
  }
  assert(['before','after'].includes(cmd) && /^focus-[a-zA-Z0-9]{6}$/.test(run),help)
  const dir = path.join(root,run)
  assert(real(dir)===dir,'unsafe run')
  const file = name=>path.join(dir,name+'.json')
  const read = name=>JSON.parse(fs.readFileSync(file(name),'utf8'))
  const save = (name,x)=>fs.writeFileSync(file(name),JSON.stringify(x),{flag:'wx'})
  const target = read('open').after.target[0]
  const now = sample(target.pid)
  assert(now.target.length===1 && now.target[0].hwnd===target.hwnd,'target mismatch')
  if(cmd==='before'){
    assert(/^[\w-]{1,64}$/.test(label || '') && now.focus && now.fg!==target.hwnd,'invalid label or foreground')
    const row = {label,before:now,exitCode:0}
    save('pending',row)
    return emit(row)
  }
  assert(['ok','failed'].includes(label),help)
  const row = read('pending')
  const fgChanged = row.before.fg!==now.fg || row.before.pid!==now.pid
  const focusChanged = now.focus ? row.before.focus!==now.focus : null
  const exitCode = Number(label!=='ok' || fgChanged || focusChanged!==false)
  const result = {...row,after:now,operation:label,fgChanged,focusChanged,exitCode}
  save('result-'+Date.now(),result)
  fs.unlinkSync(file('pending'))
  process.exitCode = exitCode
  emit(result)
}
main().catch(e=>{process.exitCode=2;emit({error:e.message,exitCode:2})})
