'use strict';

const $ = id => document.getElementById(id);
const deskTitle = document.title;
const canNotify = 'Notification' in window && window.isSecureContext;
const notificationPreference = 'gotohp-notify-on-finish';
let observedJob = null;
let lastFinishedJob = null;
let config = null;
let selection = [];
let selectionPage = 0;
let offset = 0;
let failedOnly = false;
let summary = {phase: 'idle', total: 0};
let savedQueue = null;
let queueLoaded = false;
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
const selectionPageSize = 20;
const rows = new Map();

async function api(path, body, options = {}) {
  const headers = {};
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
    const error = new Error(issue?.error || (response.status === 403 ? 'Open the upload desk using the local address printed by gotohp-rs.' : `Local server returned HTTP ${response.status}.`));
    error.status = response.status;
    throw error;
  }
  return response;
}

function message(value, id = 'notice', tone = '') {
  const node = $(id);
  node.textContent = value;
  node.dataset.tone = tone;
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
  for (const button of $('selection-rows').querySelectorAll('button')) button.disabled = pickingDisabled;
  for (const id of ['accounts-open', 'settings-open']) $(id).disabled = !config || !online;
  $('start').disabled = pickingDisabled || !queueLoaded || Boolean(savedQueue) || !selection.length || !usableAccount();
  $('cancel').hidden = !(busy() || staging);
  $('cancel').disabled = !online || stopping;
  $('retry').hidden = busy() || Boolean(staging) || !savedQueue || !summary.failed;
  $('retry').disabled = locked || !online || staging !== null;
  for (const row of rows.values()) {
    const retry = row.querySelector('.row-retry');
    retry.disabled = $('retry').disabled || busy() || !savedQueue;
    retry.hidden = !savedQueue || busy() || row.querySelector('.row-state').dataset.state !== 'failed';
  }
  $('ledger-actions').hidden = $('retry').hidden && $('cancel').hidden;
  $('phase').textContent = staging ? 'PREPARING' : stopping && busy() ? 'CANCELLING' : {
    scanning: 'SCANNING', uploading: 'UPLOADING', albums: 'ADDING TO ALBUMS',
    finished: 'FINISHED', error: 'NEEDS ATTENTION', cancelled: 'CANCELLED',
  }[summary.phase] || 'IDLE';
  $('clear').hidden = !selection.length;
  $('drop').classList.toggle('unavailable', pickingDisabled);
  $('drop-hint').textContent = staging || busy() ? 'Source selection is paused during a transfer.' :
    locked ? 'Reading your selection…' : selection.length ? 'Browsing or dropping again replaces this selection.' :
    'Drop files or folders, or browse below.';
  $('destination').textContent = config?.selected || 'Connect Google account';
  $('destination').disabled = !config || !online;
  updateText('start-hint', !online ? 'Connect to the local server to start.' :
    staging ? 'Keep this tab open until preparation finishes.' : busy() ? 'Wait for the current batch to finish.' :
    !queueLoaded ? 'Checking for a saved upload…' : savedQueue ? 'Resume or discard the saved upload before starting another.' :
    !usableAccount() ? (config?.selected ? 'Select a compatible Google account.' : 'Connect a Google account to start.') :
    !selection.length ? 'Choose files or a folder to start.' :
    config.options.album ? `Album: ${config.options.album}` : 'Uploads to your Google Photos library.');
  renderBatch();
  renderSavedQueue();
}

function renderSavedQueue() {
  $('saved-queue').hidden = !online || !savedQueue || busy() || Boolean(staging);
  $('resume-queue').disabled = $('discard-queue').disabled = locked;
  if (!savedQueue) return;
  const {pending, total, account, album} = savedQueue;
  const destination = `${account || 'Google Photos'}${album ? ` · Album: ${album}` : ''}`;
  updateText('saved-queue-detail', `${total - pending} of ${total} files confirmed · ${destination}`);
  updateText('resume-queue', pending ? `Resume ${pending} ${pending === 1 ? 'file' : 'files'}` : 'Finish saved upload');
}

function updateText(id, value) {
  if ($(id).textContent !== value) $(id).textContent = value;
}

function notificationsEnabled() {
  return canNotify && Notification.permission === 'granted' && localStorage.getItem(notificationPreference) === 'on';
}

function notificationControl() {
  const button = $('notifications');
  button.hidden = !canNotify || !config;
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
      if (permission === 'granted') {
        localStorage.setItem(notificationPreference, 'on');
        message('Keep this tab open to receive a notification when the upload finishes.', 'notice', 'info');
      }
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
  const detail = result.total || result.previously_confirmed ? counts + (result.cancelled ? ` · ${result.cancelled} cancelled` : '') +
    (result.previously_confirmed ? ` · ${result.previously_confirmed} previously confirmed` : '') : result.message || 'No files processed.';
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
  const {job_id: id, phase, total, failed} = result;
  if (phase === 'idle') document.title = deskTitle;
  else if (phase === 'scanning') document.title = `0% · ${deskTitle}`;
  else if (phase === 'uploading' || phase === 'albums') {
    document.title = `${Math.min(99, batchPercent(result))}% · ${deskTitle}`;
  } else if (phase === 'cancelled') document.title = `Cancelled · ${deskTitle}`;
  else if (phase === 'error' || failed) document.title = `Finished with errors · ${deskTitle}`;
  else if (phase === 'finished') document.title = total || result.previously_confirmed ? `100% · ${deskTitle}` : `No eligible files · ${deskTitle}`;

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

function batchPercent(result) {
  const carriedBytes = result.carried?.bytes || 0;
  const totalBytes = result.total_bytes - carriedBytes;
  if (totalBytes) return Math.floor(100 * (result.processed_bytes - carriedBytes) / totalBytes);
  const carriedCount = result.carried?.count || 0;
  const processed = result.done + result.skipped + result.failed + result.cancelled - carriedCount;
  const total = result.total - carriedCount;
  return total ? Math.floor(100 * processed / total) : 0;
}

function duration(seconds) {
  if (seconds < 60) return '<1 min';
  const minutes = Math.ceil(seconds / 60);
  if (minutes < 60) return `${minutes} min`;
  return `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

function renderBatch() {
  const visible = staging || busy();
  $('batch').hidden = !visible;
  if (visible) {
    let title = 'Scanning selected paths';
    let detail = 'Finding eligible photos and videos on the upload machine.';
    let percent = null;
    if (staging) {
      title = 'Browser → upload machine';
      if (staging.total && staging.loaded < staging.total) {
        percent = Math.floor(100 * staging.loaded / staging.total);
        detail = `${bytes(staging.loaded)} of ${bytes(staging.total)} copied. Keep this tab open.`;
      } else {
        detail = staging.total ? 'Copy complete. Preparing files for Google Photos…' : 'Copying files before uploading to Google Photos…';
      }
      document.title = `Preparing${percent === null ? '' : ` ${percent}%`} · ${deskTitle}`;
    } else if (summary.phase === 'albums') {
      title = 'Adding media to Google Photos albums';
      detail = 'File transfers are complete. Finishing album changes.';
    } else if (summary.phase === 'uploading') {
      title = 'Upload machine → Google Photos';
      percent = Math.min(99, batchPercent(summary));
      const carried = summary.carried?.count || 0;
      const processed = summary.done + summary.skipped + summary.failed + summary.cancelled - carried;
      detail = `${processed} of ${summary.total - carried} files processed`;
      const remaining = summary.total_bytes - summary.processed_bytes;
      if (remaining > 0 && latestSpeed > 0) detail += ` · about ${duration(remaining / latestSpeed)} left`;
    }
    updateText('batch-title', title);
    updateText('batch-detail', detail);
    updateText('batch-percent', percent === null ? '' : `${percent}%`);
    const meter = $('batch-progress');
    if (percent === null) meter.removeAttribute('value');
    else if (!meter.hasAttribute('value') || meter.value !== percent) meter.value = percent;
  }
  const finished = !visible && ['finished', 'error', 'cancelled'].includes(summary.phase);
  $('batch-result').hidden = !finished;
  if (finished) {
    const title = summary.phase === 'cancelled' ? 'Upload cancelled' :
      summary.phase === 'error' || summary.failed ? 'Finished with issues' :
      summary.total || summary.previously_confirmed ? 'Upload complete' : 'No eligible files';
    const counts = `${summary.done} uploaded · ${summary.skipped} skipped · ${summary.failed} failed`;
    const carried = summary.carried?.count;
    const previous = summary.previously_confirmed ? ` · ${summary.previously_confirmed} previously confirmed` : '';
    updateText('batch-result', `${title} — ${counts}${summary.cancelled ? ` · ${summary.cancelled} cancelled` : ''}${carried ? ` (${carried} not retried)` : ''}${previous}`);
  }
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
  const retry = document.createElement('button');
  retry.type = 'button';
  retry.className = 'row-retry text-button';
  retry.textContent = 'Retry file';
  retry.hidden = true;
  node.append(retry);
  return node;
}

function render(data) {
  const oldPhase = summary.phase;
  summary = data.summary;
  savedQueue = data.saved_queue || null;
  queueLoaded = true;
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
  $('empty').querySelector('p').textContent = failedOnly ? 'No failed files to show.' : {
    scanning: 'Scanning local files…', finished: summary.previously_confirmed ? 'Previously confirmed files did not need another transfer.' : 'No eligible files in this run.', error: 'The transfer could not start.',
  }[summary.phase] || 'No files in the ledger.';
  $('empty').querySelector('small').hidden = failedOnly || summary.phase !== 'idle';
  const visible = new Set(data.rows.map(row => row.id));
  for (const [id, node] of rows) if (!visible.has(id)) { node.remove(); rows.delete(id); }
  let nextRow = $('rows').firstElementChild;
  for (const row of data.rows) {
    let node = rows.get(row.id);
    if (!node) { node = makeRow(); rows.set(row.id, node); }
    if (node !== nextRow) $('rows').insertBefore(node, nextRow);
    nextRow = node.nextElementSibling;
    const [name, size, state, detail, meter, retry] = node.children;
    if (name.textContent !== row.name || name.title !== row.name) {
      name.textContent = row.name;
      name.title = row.name;
      size.textContent = bytes(row.size);
      meter.max = row.size || 1;
      retry.setAttribute('aria-label', `Retry ${row.name}`);
    }
    if (state.dataset.state !== row.stage) {
      state.textContent = row.stage === 'done' ? 'Uploaded' : row.stage;
      state.dataset.state = row.stage;
      meter.hidden = row.stage !== 'uploading';
    }
    if (detail.textContent !== row.message || !detail.dataset.ready) {
      detail.textContent = row.message;
      detail.hidden = !row.message;
      detail.dataset.ready = '1';
    }
    if (meter.value !== row.sent) meter.value = row.sent;
    retry.onclick = () => retryFiles(data.summary.job_id, row.id);
  }
  const count = failedOnly ? summary.failed : summary.total;
  $('ledger-tools').hidden = !(summary.total || failedOnly);
  $('show-failed').disabled = !summary.failed && !failedOnly;
  $('failed-report').hidden = !summary.failed;
  if (summary.failed) $('failed-report').href = `/api/failed-report?job_id=${encodeURIComponent(summary.job_id)}`;
  $('paging').hidden = count <= pageSize;
  $('range').textContent = `${offset + 1}–${Math.min(offset + pageSize, count)} / ${count}`;
  $('prev').disabled = offset === 0;
  $('next').disabled = offset + pageSize >= count;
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
        const filter = failedOnly;
        const result = await (await api(`ledger?offset=${page}&failed=${filter}`)).json();
        if (page !== offset || filter !== failedOnly) continue;
        const count = filter ? result.summary.failed : result.summary.total;
        if (page && page >= count) { offset = 0; refreshPending = true; continue; }
        render(result);
      }
    } catch (error) { message(error.message); }
    finally { refreshing = false; }
  });
}

async function listen() {
  while (true) {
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
          if (event.includes('data: job')) { sample = null; latestSpeed = 0; }
          if (event.includes('data: ')) scheduleRefresh();
        }
      }
    } catch (error) {
      if (error.status === 401) { lockDesk(); return; }
      message(error.message);
    }
    connection(false);
    await new Promise(resolve => setTimeout(resolve, 1200));
  }
}

function setSelection(items, page = 0) {
  selection = items;
  selectionPage = page;
  const count = items.length;
  const first = items[0];
  $('selection-count').textContent = count ? `${count} SELECTED` : '0 SELECTED';
  $('source-label').textContent = first?.file ? `${count} ${count === 1 ? 'file' : 'files'} · ${bytes(items.reduce((total, item) => total + item.file.size, 0))}` :
    first ? `${count} ${count === 1 ? 'local path' : 'local paths'} · size checked when upload starts` : 'JPG / HEIC / RAW / VIDEO';
  $('selection-preview').hidden = !count;
  if (!count) $('selection-preview').open = false;
  renderSelection();
  message('');
  controls();
}

function renderSelection() {
  const start = selectionPage * selectionPageSize;
  const end = Math.min(start + selectionPageSize, selection.length);
  const list = $('selection-rows');
  list.replaceChildren();
  for (let index = start; index < end; index++) {
    const item = selection[index];
    const row = document.createElement('li');
    const label = document.createElement('span');
    label.textContent = item.path;
    const size = document.createElement('small');
    size.textContent = item.file ? bytes(item.file.size) : item.folder ? 'Folder' : 'Local file';
    const remove = document.createElement('button');
    remove.type = 'button';
    remove.className = 'text-button';
    remove.textContent = 'Remove';
    remove.setAttribute('aria-label', `Remove ${item.path}`);
    remove.onclick = () => {
      selection.splice(index, 1);
      const lastPage = Math.max(0, Math.ceil(selection.length / selectionPageSize) - 1);
      setSelection(selection, Math.min(selectionPage, lastPage));
      if (!selection.length) { $('pick-files').focus(); return; }
      const buttons = list.querySelectorAll('button');
      buttons[Math.min(index - selectionPage * selectionPageSize, buttons.length - 1)].focus();
    };
    row.append(label, size, remove);
    list.append(row);
  }
  $('selection-paging').hidden = selection.length <= selectionPageSize;
  $('selection-range').textContent = `${start + 1}–${end} / ${selection.length}`;
  $('selection-prev').disabled = !start;
  $('selection-next').disabled = end === selection.length;
}

function fromFile(file) { return {file, path: file.webkitRelativePath || file.name}; }
async function pick(folder) {
  if (!config?.native_picker) { $(folder ? 'folder-input' : 'file-input').click(); return; }
  locked = true;
  controls();
  try {
    const list = await (await api('pick', {folder})).json();
    if (list.length) setSelection(list.map(path => ({path, folder})));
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
      await stageFiles(form);
    } else await api('upload', {paths: selection.map(item => item.path)});
    setLedgerFilter(false);
    setSelection([]);
    scheduleRefresh();
  } catch (error) { message(error.name === 'AbortError' ? 'Local file transfer cancelled.' : error.message); }
  finally { staging = null; locked = false; stopping = false; updateTab(summary); controls(); }
}

function stageFiles(form) {
  return new Promise((resolve, reject) => {
    const upload = new XMLHttpRequest();
    staging = {loaded: 0, total: 0, abort: () => upload.abort()};
    controls();
    upload.open('POST', '/api/spool');
    upload.responseType = 'json';
    upload.upload.onprogress = event => {
      staging.loaded = event.loaded;
      staging.total = event.lengthComputable ? event.total : 0;
      renderBatch();
    };
    upload.onload = () => {
      if (upload.status >= 200 && upload.status < 300) resolve();
      else reject(new Error(upload.response?.error || `The local server returned HTTP ${upload.status} while preparing files.`));
    };
    upload.onerror = () => reject(new Error('Could not copy files to the upload machine. Check the local connection and retry.'));
    upload.onabort = () => reject(new DOMException('Local file transfer cancelled.', 'AbortError'));
    upload.send(form);
  });
}

function setLedgerFilter(failed) {
  failedOnly = failed;
  offset = 0;
  $('queue').scrollTop = 0;
  $('show-all').setAttribute('aria-pressed', String(!failed));
  $('show-failed').setAttribute('aria-pressed', String(failed));
  scheduleRefresh();
}

window.addEventListener('beforeunload', event => {
  if (staging) { event.preventDefault(); event.returnValue = true; }
});

$('pick-files').onclick = () => pick(false);
$('pick-folder').onclick = () => pick(true);
for (const id of ['file-input', 'folder-input']) $(id).onchange = event => {
  if (event.target.files.length) setSelection(Array.from(event.target.files, fromFile));
  event.target.value = '';
};
$('start').onclick = start;
$('clear').onclick = () => { setSelection([]); $('pick-files').focus(); };
$('selection-prev').onclick = () => { selectionPage--; renderSelection(); if ($('selection-prev').disabled) $('selection-next').focus(); };
$('selection-next').onclick = () => { selectionPage++; renderSelection(); if ($('selection-next').disabled) $('selection-prev').focus(); };
$('show-all').onclick = () => setLedgerFilter(false);
$('show-failed').onclick = () => setLedgerFilter(true);
$('prev').onclick = () => { offset = Math.max(0, offset - pageSize); $('queue').scrollTop = 0; scheduleRefresh(); };
$('next').onclick = () => { offset += pageSize; $('queue').scrollTop = 0; scheduleRefresh(); };
$('cancel').onclick = async () => {
  if (staging) { staging.abort(); return; }
  if (!confirm(savedQueue ? 'Stop the remaining transfer? The saved batch can be resumed later.' :
    'Stop preparing this transfer? If no batch was saved yet, select the source again to restart.')) return;
  stopping = true;
  controls();
  try { await api('cancel', {}); }
  catch (error) { stopping = false; controls(); message(error.message); }
};
async function retryFiles(jobId, id) {
  if (locked || busy() || !online) return;
  locked = true;
  controls();
  try { message(''); await api('retry', {job_id: jobId, id}); setLedgerFilter(false); }
  catch (error) { message(error.message); }
  finally { locked = false; controls(); }
}
$('retry').onclick = () => retryFiles(summary.job_id);

async function queueAction(action) {
  if (!savedQueue || busy() || !online || locked) return;
  if (action === 'discard' && !confirm('Discard this saved batch? Temporary copies will be removed. Original files and media already in Google Photos will stay where they are.')) return;
  locked = true;
  controls();
  try {
    message('');
    await api(`queue/${action}`, {job_id: summary.job_id});
    setLedgerFilter(false);
    if (action === 'discard') message('Saved upload discarded.', 'notice', 'info');
  } catch (error) {
    message(error.message);
    scheduleRefresh();
  } finally { locked = false; controls(); }
}
$('resume-queue').onclick = () => queueAction('resume');
$('discard-queue').onclick = () => queueAction('discard');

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
  try { await api('settings', {options, proxy}); await loadConfig(); form.reset(); $('settings-dialog').close(); message('Settings saved for the next upload.', 'notice', 'info'); }
  catch (error) { message(error.message, 'settings-error'); }
  finally { submit.disabled = false; }
};

function accountRows() {
  $('account-list').replaceChildren();
  $('account-intro').textContent = config.accounts.length ? 'Choose the account to use for the next upload.' :
    'Connect your Google Photos destination once, then return here to switch accounts.';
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
$('destination').onclick = $('accounts-open').onclick;
$('account-form').onsubmit = event => {
  event.preventDefault();
  accountAction({action: 'add', value: event.currentTarget.elements.value.value}, event.submitter);
};
$('accounts-dialog').addEventListener('close', () => $('account-form').reset());
$('settings-dialog').addEventListener('close', () => $('settings-form').reset());

async function openDesk() {
  await loadConfig();
  notificationControl();
  if ($('unlock-dialog').open) $('unlock-dialog').close();
  listen();
}

function lockDesk() {
  config = null;
  savedQueue = null;
  queueLoaded = false;
  connection(false);
  $('connection').textContent = 'Upload desk locked';
  notificationControl();
  if (!$('unlock-dialog').open) $('unlock-dialog').showModal();
}

$('unlock-dialog').addEventListener('cancel', event => event.preventDefault());
$('unlock-dialog').addEventListener('close', () => {
  $('unlock-form').elements.password.type = 'password';
  $('show-password').setAttribute('aria-pressed', 'false');
  $('show-password').textContent = 'Show password';
});
$('show-password').onclick = () => {
  const input = $('unlock-form').elements.password;
  const visible = input.type === 'password';
  input.type = visible ? 'text' : 'password';
  $('show-password').setAttribute('aria-pressed', String(visible));
  $('show-password').textContent = visible ? 'Hide password' : 'Show password';
};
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
openDesk().catch(error => {
  if (error.status === 401) lockDesk();
  else { connection(false); message(error.message); }
});
