'use strict';

const $ = id => document.getElementById(id);
const fragment = location.hash.slice(1);
if (fragment) {
  sessionStorage.setItem('gotohp-key', fragment);
  history.replaceState(null, '', location.pathname);
}
const token = sessionStorage.getItem('gotohp-key');
const deskTitle = document.title;
const canNotify = 'Notification' in window && window.isSecureContext;
const notificationPreference = 'gotohp-notify-on-finish';
let observedJob = null;
let lastFinishedJob = null;
let config = null;
let selection = [];
let offset = 0;
let summary = {phase: 'idle', total: 0};
let locked = false;
let staging = null;
let stopping = false;
let online = false;
let refreshPending = false;
let refreshing = false;
let notice = '';
let latestSpeed = 0;
let sample = null;
const pageSize = 50;
const rows = new Map();

async function api(path, body, options = {}) {
  const headers = {'x-session-token': token};
  const request = {headers, ...options};
  if (body !== undefined) {
    request.method = 'POST';
    request.body = body;
    if (!(body instanceof FormData)) {
      headers['content-type'] = 'application/json';
      request.body = JSON.stringify(body);
    }
  }
  const response = await fetch(`/api/${path}`, request);
  if (!response.ok) {
    const issue = await response.json().catch(() => null);
    const error = new Error(issue?.error || (response.status === 403 ? 'Reopen the launch URL from your terminal.' : `Local server returned HTTP ${response.status}.`));
    error.status = response.status;
    throw error;
  }
  return response;
}

function message(value, id = 'notice') {
  const node = $(id);
  node.textContent = value;
  node.hidden = !value;
  if (id === 'notice') notice = value;
}

function connection(value) {
  online = value;
  $('connection').textContent = value ? 'Local server connected' : 'Local server disconnected';
  document.querySelector('.edition i').classList.toggle('offline', !value);
  controls();
}

function busy() { return ['scanning', 'uploading', 'albums'].includes(summary.phase); }
function usableAccount() { return config?.accounts.some(account => account.email === config.selected && !account.token_binding); }

function controls() {
  const pickingDisabled = locked || busy() || !online;
  for (const id of ['pick-files', 'pick-folder', 'clear']) $(id).disabled = pickingDisabled;
  for (const id of ['accounts-open', 'settings-open']) $(id).disabled = !config || !online;
  $('start').disabled = pickingDisabled || !selection.length || !usableAccount();
  $('cancel').hidden = !(busy() || staging);
  $('cancel').disabled = !online || stopping;
  $('retry').hidden = busy() || Boolean(staging) || !summary.failed;
  $('retry').disabled = locked || !online;
  $('phase').textContent = staging ? 'READING FILES' : stopping && busy() ? 'CANCELLING' : summary.phase.toUpperCase();
  $('selection-count').textContent = `${selection.length} SELECTED`;
  $('clear').hidden = !selection.length;
  const first = selection[0];
  $('source-label').textContent = first ? `${first.path}${selection.length > 1 ? ` + ${selection.length - 1} more` : ''}` : 'JPG / HEIC / RAW / VIDEO';
  $('destination').textContent = config?.selected
    ? `${config.selected}${usableAccount() ? '' : ' · token binding required'}` : 'No Google account selected';
  if (staging) document.title = `Preparing · ${deskTitle}`;
}

function notificationsEnabled() {
  return canNotify && Notification.permission === 'granted' && localStorage.getItem(notificationPreference) === 'on';
}

function notificationControl() {
  const button = $('notifications');
  button.hidden = !canNotify || !token;
  if (button.hidden) return;
  const enabled = notificationsEnabled();
  button.setAttribute('aria-pressed', String(enabled));
  button.textContent = enabled ? 'Notifications on' : 'Notify on finish';
}

$('notifications').onclick = async () => {
  if (notificationsEnabled()) {
    localStorage.removeItem(notificationPreference);
  } else {
    try {
      const permission = await Notification.requestPermission();
      if (permission === 'granted') localStorage.setItem(notificationPreference, 'on');
      else if (permission === 'denied') message('Notifications are blocked. Allow them in your browser’s site settings.');
    } catch (error) { message(`Could not enable notifications: ${error.message}`); }
  }
  notificationControl();
};
window.addEventListener('storage', event => { if (event.key === notificationPreference) notificationControl(); });
notificationControl();

function finishNotification(result) {
  if (!notificationsEnabled()) return;
  const title = result.phase === 'cancelled' ? 'Upload cancelled' : result.phase === 'error' || result.failed ? 'Upload finished with errors' : 'Upload finished';
  const counts = `${result.done} uploaded · ${result.skipped} skipped · ${result.failed} failed`;
  const detail = result.total ? counts + (result.cancelled ? ` · ${result.cancelled} cancelled` : '') : result.message || 'No files processed.';
  const tag = `gotohp-${result.job_id}`;
  const show = () => {
    const last = localStorage.getItem('gotohp-last-notification');
    if (last === result.job_id) return;
    localStorage.setItem('gotohp-last-notification', result.job_id);
    try {
      const notification = new Notification(title, {body: detail, tag});
      notification.onclick = () => { window.focus(); notification.close(); };
    } catch (_) { /* The tab title and ledger still show the result if the OS cannot display it. */ }
  };
  if (navigator.locks) navigator.locks.request('gotohp-finish-notification', show).catch(() => {});
  else show();
}

function updateTab(result) {
  const {job_id: id, phase, total_bytes: totalBytes, processed_bytes: processed, total, done, skipped, failed, cancelled} = result;
  if (phase === 'idle') document.title = deskTitle;
  else if (phase === 'scanning') document.title = `0% · ${deskTitle}`;
  else if (phase === 'uploading' || phase === 'albums') {
    const ratio = totalBytes ? processed / totalBytes : total ? (done + skipped + failed + cancelled) / total : 0;
    document.title = `${Math.min(99, Math.floor(100 * ratio))}% · ${deskTitle}`;
  } else if (phase === 'cancelled') document.title = `Cancelled · ${deskTitle}`;
  else if (phase === 'error' || failed) document.title = `Finished with errors · ${deskTitle}`;
  else if (phase === 'finished') document.title = total ? `100% · ${deskTitle}` : `No eligible files · ${deskTitle}`;

  const terminal = ['finished', 'error', 'cancelled'].includes(phase);
  if (terminal && observedJob !== null && lastFinishedJob !== id) finishNotification(result);
  if (terminal) lastFinishedJob = id;
  observedJob = id;
}

function bytes(value) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let index = 0;
  while (value >= 1024 && index < units.length - 1) { value /= 1024; index++; }
  return `${index ? value.toFixed(1) : value} ${units[index]}`;
}

function makeRow() {
  const node = document.createElement('li');
  node.className = 'row';
  for (const name of ['name', 'size', 'state', 'message']) {
    const cell = document.createElement('span');
    cell.className = `row-${name}`;
    node.append(cell);
  }
  const meter = document.createElement('progress');
  meter.setAttribute('aria-label', 'File transfer progress');
  node.append(meter);
  return node;
}

function render(data) {
  const oldPhase = summary.phase;
  summary = data.summary;
  updateTab(summary);
  if (!busy()) stopping = false;
  if (summary.message) message(summary.message);
  else if (oldPhase !== summary.phase && notice) message('');
  for (const key of ['done', 'skipped', 'failed']) $(key).textContent = String(summary[key]).padStart(2, '0');
  const at = performance.now();
  if (busy() && sample && at > sample.at + 450) {
    latestSpeed = Math.max(0, (summary.sent - sample.sent) * 1000 / (at - sample.at));
    sample = {at, sent: summary.sent};
  } else if (!sample) sample = {at, sent: summary.sent};
  if (!busy()) { sample = null; latestSpeed = 0; }
  $('transfer-meta').textContent = `${bytes(summary.sent)} sent${latestSpeed > 0 ? ` · ${bytes(latestSpeed)}/s` : ''}${summary.cancelled ? ` · ${summary.cancelled} cancelled` : ''}`;
  $('empty').hidden = Boolean(data.rows.length);
  $('empty').querySelector('p').textContent = {
    scanning: 'Scanning local files…', finished: 'No eligible files in this run.', error: 'The transfer could not start.',
  }[summary.phase] || 'No files in the ledger.';
  $('empty').querySelector('small').hidden = summary.phase !== 'idle';
  const visible = new Set(data.rows.map(row => row.id));
  for (const [id, node] of rows) if (!visible.has(id)) { node.remove(); rows.delete(id); }
  for (const row of data.rows) {
  let node = rows.get(row.id);
    if (!node) { node = makeRow(); rows.set(row.id, node); $('rows').append(node); }
    const [name, size, state, detail, meter] = node.children;
    if (name.title !== row.name) {
      name.textContent = row.name.split(/[\\/]/).at(-1);
      name.title = row.name;
      size.textContent = bytes(row.size);
      meter.max = row.size || 1;
    }
    if (state.dataset.state !== row.stage) {
      state.textContent = row.stage;
      state.dataset.state = row.stage;
      meter.hidden = row.stage !== 'uploading';
    }
    if (detail.textContent !== row.message || !detail.dataset.ready) {
      detail.textContent = row.message;
      detail.hidden = !row.message;
      detail.dataset.ready = '1';
    }
    if (meter.value !== row.sent) meter.value = row.sent;
  }
  $('paging').hidden = summary.total <= pageSize;
  $('range').textContent = `${offset + 1}–${Math.min(offset + pageSize, summary.total)} / ${summary.total}`;
  $('prev').disabled = offset === 0;
  $('next').disabled = offset + pageSize >= summary.total;
  controls();
}

function scheduleRefresh() {
  refreshPending = true;
  if (refreshing) return;
  refreshing = true;
  // Background tabs pause animation frames; the server already throttles updates.
  queueMicrotask(async () => {
    try {
      while (refreshPending) {
        refreshPending = false;
        const page = offset;
        const result = await (await api(`ledger?offset=${page}`)).json();
        if (page !== offset) continue;
        if (page && page >= result.summary.total) { offset = 0; refreshPending = true; continue; }
        render(result);
      }
    } catch (error) { message(error.message); }
    finally { refreshing = false; }
  });
}

async function listen() {
  while (token) {
    try {
      const response = await api('events');
      connection(true);
      const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
      let buffer = '';
      while (true) {
        const {value, done} = await reader.read();
        if (done) break;
        buffer += value;
        const events = buffer.split('\n\n');
        buffer = events.pop();
        for (const event of events) {
          if (event.includes('data: job')) { offset = 0; sample = null; latestSpeed = 0; }
          if (event.includes('data: ')) scheduleRefresh();
        }
      }
    } catch (error) { message(error.message); }
    connection(false);
    await new Promise(resolve => setTimeout(resolve, 1200));
  }
}

function setSelection(items) {
  selection = items;
  message('');
  controls();
}

function fromFile(file) { return {file, path: file.webkitRelativePath || file.name}; }
async function pick(folder) {
  if (!config?.native_picker) { $(folder ? 'folder-input' : 'file-input').click(); return; }
  locked = true;
  controls();
  try {
    const list = await (await api('pick', {folder})).json();
    if (list.length) setSelection(list.map(path => ({path})));
  } catch (error) { message(error.message); }
  finally { locked = false; controls(); }
}

async function readEntry(entry, prefix, output) {
  const path = prefix + entry.name;
  if (entry.isFile) { output.push({path, file: await new Promise((resolve, reject) => entry.file(resolve, reject))}); return; }
  if (!entry.isDirectory) return;
  const reader = entry.createReader();
  while (true) {
    const entries = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
    if (!entries.length) break;
    for (const child of entries) await readEntry(child, `${path}/`, output);
  }
}

for (const name of ['dragover', 'drop']) window.addEventListener(name, event => event.preventDefault());
$('drop').addEventListener('dragover', event => {
  if (!locked && !busy() && online && event.dataTransfer.types.includes('Files')) {
    event.dataTransfer.dropEffect = 'copy';
    $('drop').classList.add('over');
  }
});
$('drop').addEventListener('dragleave', event => { if (!$('drop').contains(event.relatedTarget)) $('drop').classList.remove('over'); });
$('drop').addEventListener('drop', async event => {
  $('drop').classList.remove('over');
  if (locked || busy() || !online) return;
  const entries = Array.from(event.dataTransfer.items, item => item.webkitGetAsEntry?.()).filter(Boolean);
  const fallback = Array.from(event.dataTransfer.files, fromFile);
  locked = true;
  controls();
  try {
    const selected = [];
    for (const entry of entries) await readEntry(entry, '', selected);
    if (selected.length || fallback.length) setSelection(selected.length ? selected : fallback);
  } catch (error) { message(`Cannot read dropped files: ${error.message}`); }
  finally { locked = false; controls(); }
});

async function start() {
  message('');
  if (config.options.delete_from_host && !selection[0].file && !confirm('Delete each local original after Google confirms it is saved?')) return;
  locked = true;
  controls();
  try {
    if (selection[0].file) {
      const form = new FormData();
      for (const {path, file} of selection) {
        const descriptor = new URLSearchParams({file: JSON.stringify({path, modified: file.lastModified})});
        form.append(descriptor.toString(), file, 'media');
      }
      staging = new AbortController();
      controls();
      await api('spool', form, {signal: staging.signal});
    } else await api('upload', {paths: selection.map(item => item.path)});
    setSelection([]);
    scheduleRefresh();
  } catch (error) { message(error.name === 'AbortError' ? 'Local file transfer cancelled.' : error.message); }
  finally { staging = null; locked = false; stopping = false; updateTab(summary); controls(); }
}

$('pick-files').onclick = () => pick(false);
$('pick-folder').onclick = () => pick(true);
for (const id of ['file-input', 'folder-input']) $(id).onchange = event => {
  if (event.target.files.length) setSelection(Array.from(event.target.files, fromFile));
  event.target.value = '';
};
$('start').onclick = start;
$('clear').onclick = () => setSelection([]);
$('prev').onclick = () => { offset = Math.max(0, offset - pageSize); $('queue').scrollTop = 0; scheduleRefresh(); };
$('next').onclick = () => { offset += pageSize; $('queue').scrollTop = 0; scheduleRefresh(); };
$('cancel').onclick = async () => {
  if (staging) { staging.abort(); return; }
  stopping = true;
  controls();
  try { await api('cancel', {}); }
  catch (error) { stopping = false; controls(); message(error.message); }
};
$('retry').onclick = async () => {
  locked = true;
  controls();
  try { message(''); await api('retry', {}); scheduleRefresh(); }
  catch (error) { message(error.message); }
  finally { locked = false; controls(); }
};

async function loadConfig() {
  config = await (await api('settings')).json();
  $('version').textContent = `LOCAL EDITION / V${config.version}`;
  controls();
}

for (const button of document.querySelectorAll('[data-close]')) button.onclick = () => $(button.dataset.close).close();
$('settings-open').onclick = () => {
  const form = $('settings-form');
  form.reset();
  if (!$('test-upload-speed').disabled) $('worker-suggestion').textContent = 'Tests from the upload machine using up to 8 MiB of test data sent to Cloudflare.';
  for (const [key, value] of Object.entries(config.options)) {
    const input = form.elements.namedItem(key);
    if (!input) continue;
    if (input.type === 'checkbox') input.checked = Boolean(value);
    else input.value = value ?? '';
  }
  form.elements.proxy.placeholder = config.proxy_configured ? 'Saved · type to replace' : 'Optional';
  $('clear-proxy-row').hidden = !config.proxy_configured;
  message('', 'settings-error');
  $('settings-dialog').showModal();
};
$('test-upload-speed').onclick = async () => {
  const button = $('test-upload-speed');
  const manual = $('recommend-workers');
  const input = $('upload-speed');
  const output = $('worker-suggestion');
  button.disabled = manual.disabled = input.disabled = true;
  output.textContent = 'Testing the upload machine’s connection…';
  try {
    const result = await (await api('upload-speed', {})).json();
    if (!$('settings-dialog').open) return;
    input.value = String(Math.max(0.01, Number(result.upload_mbps.toPrecision(3))));
    $('settings-form').elements.upload_threads.value = result.workers;
    output.textContent = `${input.value} Mbps measured · ${result.workers} ${result.workers === 1 ? 'worker' : 'workers'} suggested. Save settings to use this for your next upload.`;
  } catch (error) {
    output.textContent = `${error.message} You can still enter your upload speed manually.`;
  } finally {
    button.disabled = manual.disabled = input.disabled = false;
  }
};
$('recommend-workers').onclick = async () => {
  const input = $('upload-speed');
  const output = $('worker-suggestion');
  const button = $('recommend-workers');
  const speed = input.valueAsNumber;
  if (!Number.isFinite(speed) || speed <= 0) {
    output.textContent = 'Enter a positive upload speed in Mbps.';
    input.focus();
    return;
  }
  button.disabled = true;
  try {
    const workers = await (await api(`worker-recommendation?upload_mbps=${encodeURIComponent(speed)}`)).json();
    if (!$('settings-dialog').open || input.valueAsNumber !== speed) return;
    $('settings-form').elements.upload_threads.value = workers;
    output.textContent = `${workers} ${workers === 1 ? 'worker' : 'workers'} for ${speed} Mbps. Save settings to use this for your next upload.`;
  } catch (error) { output.textContent = error.message; }
  finally { button.disabled = false; }
};
$('upload-speed').onkeydown = event => {
  if (event.key === 'Enter') { event.preventDefault(); $('recommend-workers').click(); }
};
$('settings-form').onsubmit = async event => {
  event.preventDefault();
  const submit = event.submitter;
  submit.disabled = true;
  const options = {...config.options};
  const form = event.currentTarget;
  for (const input of form.elements) {
    if (!input.name || ['proxy', 'clear_proxy'].includes(input.name)) continue;
    options[input.name] = input.type === 'checkbox' ? input.checked : input.type === 'number' ? input.valueAsNumber : input.value;
  }
  const proxy = form.elements.clear_proxy.checked ? '' : form.elements.proxy.value || undefined;
  try { await api('settings', {options, proxy}); await loadConfig(); form.reset(); $('settings-dialog').close(); }
  catch (error) { message(error.message, 'settings-error'); }
  finally { submit.disabled = false; }
};

function accountRows() {
  $('account-list').replaceChildren();
  for (const account of config.accounts) {
    const row = document.createElement('li');
    row.className = 'account-row';
    const label = document.createElement('span');
    label.textContent = `${account.email}${account.token_binding ? ' · token binding required' : ''}`;
    row.append(label);
    for (const action of ['select', 'remove']) {
      const button = document.createElement('button');
      button.type = 'button';
      const selected = action === 'select' && account.email === config.selected;
      button.textContent = selected ? 'Selected' : action;
      button.disabled = selected || (action === 'select' && account.token_binding);
      button.onclick = () => accountAction({action, email: account.email}, button);
      row.append(button);
    }
    $('account-list').append(row);
  }
}

async function accountAction(action, button) {
  if (action.action === 'remove' && !confirm(`Remove the saved credential for ${action.email}?`)) return;
  button.disabled = true;
  message('', 'account-error');
  try { await api('accounts', action); await loadConfig(); accountRows(); $('account-form').reset(); }
  catch (error) { message(error.message, 'account-error'); }
  finally { button.disabled = false; }
}

$('accounts-open').onclick = () => { accountRows(); message('', 'account-error'); $('accounts-dialog').showModal(); };
$('account-form').onsubmit = event => {
  event.preventDefault();
  accountAction({action: 'add', value: event.currentTarget.elements.value.value}, event.submitter);
};
$('accounts-dialog').addEventListener('close', () => $('account-form').reset());
$('settings-dialog').addEventListener('close', () => $('settings-form').reset());

async function openDesk() {
  await loadConfig();
  if ($('unlock-dialog').open) $('unlock-dialog').close();
  listen();
}

$('unlock-dialog').addEventListener('cancel', event => event.preventDefault());
$('unlock-form').onsubmit = async event => {
  event.preventDefault();
  const form = event.currentTarget;
  const input = form.elements.password;
  const submit = event.submitter;
  submit.disabled = true;
  message('', 'unlock-error');
  try {
    await api('unlock', {password: input.value});
    input.value = '';
    await openDesk();
  } catch (error) {
    message(error.message, 'unlock-error');
    input.select();
  } finally { submit.disabled = false; }
};

controls();
if (token) {
  openDesk().catch(error => {
    if (error.status === 401) $('unlock-dialog').showModal();
    else { connection(false); message(error.message); }
  });
} else {
  connection(false);
  message('Open the full local launch URL printed by gotohp-rs.');
}
