// Renders demo.html to docs/media/yestkvm-demo.mp4 and .gif. Needs Node 22+, Edge and ffmpeg:
//   node docs/media/src/render.mjs windows    (pictures of the windows for the Alt+Tab list)
//   cargo test -p kvm-ui -- --ignored for_video
//   node docs/media/src/render.mjs            (or: ... 5.5 12 for single frames in target/demo)
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '../../..');
const out = resolve(root, 'target/demo');
const fps = 30;
const windows = process.argv[2] === 'windows';
const only = windows ? [] : process.argv.slice(2).map(Number);
const edge = process.env.BROWSER_EXE ?? 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe';

rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });
const browser = spawn(edge, [
  '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${out}/profile`, '--allow-file-access-from-files',
  '--no-first-run', '--disable-extensions', '--hide-scrollbars',
  // Edge repeats part of the picture when its window is smaller than what is captured.
  '--window-size=1920,1300', 'about:blank',
]);
const port = await new Promise((done, fail) => {
  let log = '';
  browser.stderr.on('data', data => {
    log += data;
    const found = log.match(/ws:\/\/127\.0\.0\.1:(\d+)\//);
    if (found) done(found[1]);
  });
  browser.on('exit', () => fail(new Error(log)));
});
const page = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find(p => p.type === 'page');
const socket = new WebSocket(page.webSocketDebuggerUrl);
await new Promise(done => socket.addEventListener('open', done));
let last = 0;
const waiting = new Map();
socket.addEventListener('message', ({ data }) => {
  const { id, result, error } = JSON.parse(data);
  if (!waiting.has(id)) return;
  const [done, fail] = waiting.get(id);
  waiting.delete(id);
  error ? fail(new Error(error.message)) : done(result);
});
const send = (method, params = {}) => new Promise((done, fail) => {
  waiting.set(++last, [done, fail]);
  socket.send(JSON.stringify({ id: last, method, params }));
});
const run = async expression => {
  const { result, exceptionDetails } = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
  if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
  return result.value;
};

try {
  await send('Emulation.setDeviceMetricsOverride', { width: 1920, height: 1080, deviceScaleFactor: 1, mobile: false });
  await send('Page.navigate', { url: pathToFileURL(resolve(here, 'demo.html')).href });
  await new Promise(done => setTimeout(done, 1500));
  for (const id of windows ? ['notes', 'chat', 'report', 'call'] : []) {
    const [width, height] = await run(`onlyWindow('${id}')`);
    const { data } = await send('Page.captureScreenshot', { format: 'png', clip: { x: 0, y: 0, width, height, scale: 1 } });
    writeFileSync(resolve(root, `target/window-${id}.png`), Buffer.from(data, 'base64'));
    await send('Page.reload');
    await new Promise(done => setTimeout(done, 1000));
  }
  const duration = windows ? 0 : await run('DURATION');
  const times = only.length ? only : Array.from({ length: duration * fps }, (_, i) => i / fps);
  for (const [i, t] of times.entries()) {
    await run(`seek(${t}); Promise.all([...document.images].filter(i => i.src).map(i => i.decode()))`);
    const { data } = await send('Page.captureScreenshot', { format: 'png' });
    writeFileSync(`${out}/${only.length ? `at-${t}` : String(i).padStart(4, '0')}.png`, Buffer.from(data, 'base64'));
  }
} finally {
  browser.kill();
}

if (!only.length && !windows) {
  const ffmpeg = (...args) => {
    if (spawnSync('ffmpeg', ['-y', '-v', 'error', ...args], { stdio: 'inherit' }).status) process.exit(1);
  };
  const frames = ['-framerate', `${fps}`, '-i', `${out}/%04d.png`];
  const media = resolve(here, '..');
  ffmpeg(...frames, '-c:v', 'libx264', '-crf', '20', '-preset', 'slow', '-pix_fmt', 'yuv420p', '-movflags', '+faststart', `${media}/yestkvm-demo.mp4`);
  ffmpeg(...frames, '-filter_complex',
    'fps=15,scale=1280:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=256:stats_mode=full[p];[b][p]paletteuse=dither=none:diff_mode=rectangle',
    `${media}/yestkvm-demo.gif`);
}
