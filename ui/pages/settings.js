import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { invoke } from '../api.js';
import { t } from '../i18n.js';
import { Icon } from '../icons.js';
import { useStore, editSettings, openSheet, toast, setState, state } from '../store.js';
import { Avatar, NumberField, Row, Section, Segmented, Select, Switch, TextField } from '../components.js';
import { FirewallRow, copyInvite } from './share.js';
import { isSharing } from './share.js';
import { isWatching } from './watch.js';

export function pasteInvite() {
  return invoke('invite_preview', { text: null })
    .then((preview) => {
      if (preview.ok) routeInvite(preview);
      else openSheet('paste', {});
    })
    .catch(() => openSheet('paste', {}));
}

export function routeInvite(preview) {
  if (preview.alreadyMember) toast(t('group.alreadyIn', { group: preview.groupName }), { kind: 'info' });
  else openSheet('join', { preview });
}

function ToolRow({ kind, name, tool, value, onChange, hint }) {
  const browse = async () => {
    try {
      const path = await invoke('tool_browse', { kind });
      if (path) onChange(path);
    } catch (e) { toast(String(e), { kind: 'warn' }); }
  };
  return html`<${Row} name=${name} hint=${tool?.path ? tool.path : hint}>
    ${tool?.path
      ? html`<span class="badge green"><${Icon} name="check" style="width:11px;height:11px" />${t('settings.found')}</span>`
      : html`<span class="badge red">${t('settings.missing')}</span>`}
    <button class="btn" onClick=${browse}><${Icon} name="folder" />${t('settings.browse')}</button>
    ${value && html`<button class="btn" onClick=${() => onChange('')}>${t('settings.auto')}</button>`}
  <//>`;
}

function autostartHint(autostart, mac) {
  if (autostart.disabled) return t('settings.autostartDisabled');
  if (autostart.other) return t('settings.autostartOther', { path: autostart.other });
  return t(mac ? 'settings.autostartHintMac' : 'settings.autostartHint');
}

async function setAutostart(on) {
  setState({ autostart: { ...state.autostart, on } });
  try {
    setState({ autostart: await invoke('autostart_set', { on }) });
  } catch (e) {
    toast(String(e), { kind: 'warn' });
    invoke('autostart_get').then((autostart) => setState({ autostart })).catch(() => {});
  }
}

function adminInputHint(helper, waiting) {
  if (waiting) return t('settings.adminInputWait');
  if (helper.notNeeded) return t('settings.adminInputNotNeeded');
  if (!helper.bundled && !helper.installed) return t('settings.adminInputMissing');
  if (helper.outdated) return t('settings.adminInputOutdated');
  if (helper.older) return t('settings.adminInputOlder');
  return t(helper.installed ? 'settings.adminInputOn' : 'settings.adminInputHint');
}

/** Sets the input service up or takes it away: Windows' permission prompt comes up and the call waits for the answer. */
async function setAdminInput(on, setWaiting) {
  setWaiting(true);
  try {
    setState({ inputHelper: await invoke('input_helper_set', { on }) });
  } catch (e) {
    toast(String(e), { kind: 'warn' });
    invoke('input_helper_get').then((inputHelper) => setState({ inputHelper })).catch(() => {});
  }
  setWaiting(false);
}

function AdminInputRow({ helper }) {
  const [waiting, setWaiting] = useState(false);
  let control;
  if (helper.notNeeded) {
    control = html`<span class="value">${t('settings.adminInputNotNeededBadge')}</span>`;
  } else if (helper.outdated || helper.older) {
    control = html`<button class="btn tinted" disabled=${waiting} onClick=${() => setAdminInput(true, setWaiting)}>
      <${Icon} name="shield" />${t('settings.adminInputUpdate')}</button>`;
  } else {
    control = html`<${Switch} on=${helper.installed} disabled=${waiting || (!helper.bundled && !helper.installed)}
      onChange=${(on) => setAdminInput(on, setWaiting)} />`;
  }
  return html`<${Row} name=${t('settings.adminInput')} tile="cursor" hint=${adminInputHint(helper, waiting)}>${control}<//>`;
}

/** The port a fixed port starts at when switched on: next to the signaling server's echo (18651), outside Windows' dynamic range. */
const FIXED_PORT_DEFAULT = 18652;

function fixedPortHint(port, view) {
  const lan = view?.lanIpv4 || t('settings.fixedPortThisPc');
  if (view?.pending) return port ? t('settings.fixedPortPending', { port }) : t('settings.fixedPortPendingOff');
  if (!port) return t('settings.fixedPortOff');
  if (view?.taken) return t('settings.fixedPortTaken', { port, actual: view.ipv4Port });
  if (view?.inUse) return t('settings.fixedPortInUse', { port, lan });
  return t('settings.fixedPortOn', { port, lan });
}

/** A UDP port forwarded to this computer by hand, for routers whose UPnP does not work (docs/network.md §1.1). */
function FixedPortRow({ port, view }) {
  const [last, setLast] = useState(port || FIXED_PORT_DEFAULT);
  const set = (fixedPort) => editSettings('sender', { fixedPort });
  return html`<${Row} name=${t('settings.fixedPort')} hint=${fixedPortHint(port, view)}>
    ${port > 0 && html`<span class="unit">UDP</span>
      <${NumberField} value=${port} min=${1024} max=${65535} width=${72} onChange=${(v) => { setLast(v); set(v); }} />`}
    <${Switch} on=${port > 0} onChange=${(on) => set(on ? last : 0)} />
  <//>`;
}

export function SettingsPage() {
  const s = useStore();
  const { ui, sender, receiver } = s.settings;
  const busy = isSharing(s.status) || isWatching(s.status);
  const watching = isWatching(s.status);
  const mac = s.init.platform === 'macos';
  const setR = (patch) => editSettings('receiver', patch);

  // the entry belongs to the system (Task Manager can turn it off): look again whenever the page opens
  useEffect(() => {
    invoke('autostart_get').then((autostart) => setState({ autostart })).catch(() => {});
    invoke('input_helper_get').then((inputHelper) => setState({ inputHelper })).catch(() => {});
  }, []);

  return html`
    <div class="page-head"><div class="titles"><h1>${t('settings.title')}</h1></div></div>

    <${Section} title=${t('settings.general')}>
      <${Row} name=${t('settings.language')} tile="globe">
        <${Select} value=${ui.language} onChange=${(v) => editSettings('ui', { language: v })}
          options=${[{ value: 'auto', label: t('settings.langAuto') }, { value: 'en', label: 'English' }, { value: 'zh', label: '简体中文' }, { value: 'ja', label: '日本語' }]} />
      <//>
      <${Row} name=${t('settings.appearance')} tile="sparkles">
        <${Segmented} value=${ui.theme} onChange=${(v) => editSettings('ui', { theme: v })}
          options=${[{ value: 'auto', label: t('settings.themeAuto') }, { value: 'light', label: t('settings.themeLight') }, { value: 'dark', label: t('settings.themeDark') }]} />
      <//>
      ${s.autostart?.supported && html`<${Row} name=${t('settings.autostart')} tile="bolt" hint=${autostartHint(s.autostart, mac)}>
        <${Switch} on=${s.autostart.on} onChange=${setAutostart} />
      <//>`}
      ${s.inputHelper?.supported && html`<${AdminInputRow} helper=${s.inputHelper} />`}
      <${Row} name=${t('settings.clipboardSync')} tile="clipboard" hint=${t(mac ? 'settings.clipboardSyncHintMac' : 'settings.clipboardSyncHint')}>
        <${Switch} on=${ui.clipboardSync} onChange=${(v) => editSettings('ui', { clipboardSync: v })} />
      <//>
    <//>

    <${Section} title=${t('settings.group')} note=${t('settings.groupNote')}>
      <div class="person row">
        <${Avatar} name=${s.group.groupName} size="large" />
        <div class="who">
          <div class="pname" style="font-size:14px">${s.group.groupName}</div>
          <div class="pmeta">${t('group.as', { name: s.group.displayName })}</div>
        </div>
        <div class="pactions">
          <button class="btn tinted" onClick=${copyInvite}><${Icon} name="copy" />${t('group.copyInvite')}</button>
        </div>
      </div>
      <${Row} name=${t('settings.thisDevice')} hint=${t('settings.thisDeviceHint')}>
        <span class="code" style="font-size:12.5px">${s.init.device}</span>
      <//>
      <${Row} name=${t('settings.myName')} hint=${t('settings.myNameHint')}>
        <${TextField} value=${s.group.displayName} maxLength=${24} disabled=${busy} className=""
          onChange=${async (v) => {
            if (!v) return;
            try { setState({ group: await invoke('group_rename', { displayName: v }) }); } catch (e) { toast(String(e), { kind: 'warn' }); }
          }} />
      <//>
      <${Row} name=${t('settings.otherGroup')} hint=${t('settings.otherGroupHint')} disabled=${busy}>
        <button class="btn" onClick=${pasteInvite}><${Icon} name="clipboard" />${t('group.pasteInvite')}</button>
        <button class="btn" onClick=${() => openSheet('create', {})}><${Icon} name="plus" />${t('group.create')}</button>
      <//>
      ${s.init.caps.clipboardWatch && html`<${Row} name=${t('settings.detectClipboard')} hint=${t('settings.detectClipboardHint')}>
        <${Switch} on=${s.group.detectClipboard}
          onChange=${async (v) => { try { setState({ group: await invoke('group_detect_clipboard', { on: v }) }); } catch (e) { toast(String(e), { kind: 'warn' }); } }} />
      <//>`}
    <//>

    <${Section} title=${t('settings.tools')} note=${mac ? t('settings.toolsNoteMac') : t('settings.toolsNote')}>
      <${ToolRow} kind="ffmpeg" name="ffmpeg" tool=${s.tools.ffmpeg} value=${sender.ffmpegPath} hint=${t('settings.ffmpegHint')}
        onChange=${(v) => { editSettings('sender', { ffmpegPath: v }); editSettings('receiver', { ffmpegPath: v }); }} />
      <${ToolRow} kind="mpv" name="mpv" tool=${s.tools.mpv} value=${receiver.mpvPath} hint=${t('settings.mpvHint')}
        onChange=${(v) => setR({ mpvPath: v })} />
    <//>

    <${Section} title=${t('settings.playback')}>
      <${Row} name=${t('settings.hwdec')}>
        <${Select} value=${receiver.hwDec} onChange=${(v) => setR({ hwDec: v })}
          options=${s.init.hwDecModes.map((m) => ({ value: m.id, label: m.name }))} />
      <//>
      <${Row} name=${t('settings.expectedBitrate')} hint=${t('settings.expectedBitrateHint')} disabled=${watching}>
        <${NumberField} value=${receiver.expectedBitrateMbps} min=${1} max=${1000} onChange=${(v) => setR({ expectedBitrateMbps: v })} />
        <span class="unit">Mbps</span>
      <//>
      <${Row} name=${t('settings.targetPeak')} hint=${t('settings.targetPeakHint')} disabled=${watching}>
        <${NumberField} value=${receiver.targetPeakNits} min=${0} max=${10000} onChange=${(v) => setR({ targetPeakNits: v })} />
        <span class="unit">nit</span>
      <//>
      <${Row} name=${t('settings.screen')} hint=${t('settings.screenHint')} disabled=${watching}>
        <${NumberField} value=${receiver.fullscreenScreen} min=${0} max=${32} onChange=${(v) => setR({ fullscreenScreen: v })} />
      <//>
      <${Row} name=${t('settings.catchUp')} hint=${t('settings.catchUpHint')}>
        <${Switch} on=${receiver.autoCatchUp} onChange=${(v) => setR({ autoCatchUp: v })} />
      <//>
      <${Row} name=${t('settings.frontend')} hint=${t('settings.frontendHint')} disabled=${watching}>
        <${Select} value=${receiver.frontend} onChange=${(v) => setR({ frontend: v })}
          options=${[
            { value: 0, label: t('settings.frontendAuto') },
            { value: 1, label: t('settings.frontendPipe') },
            { value: 2, label: t('settings.frontendMpv') },
          ]} />
      <//>
    <//>

    <${Section} title=${t('settings.network')}
      note=${s.firewall?.applicable ? t(sender.fixedPort ? 'firewall.noteFixed' : 'firewall.note') : null}>
      ${s.firewall?.applicable && html`<${FirewallRow} firewall=${s.firewall} />`}
      <${FixedPortRow} port=${sender.fixedPort} view=${s.status.share?.fixedPort} />
    <//>

    <${Section} title=${t('settings.about')}>
      <${Row} name="HdrCast" hint=${t('settings.aboutHint')}>
        <span class="value">${s.init.version}</span>
      <//>
      <${Row} name=${t('settings.files')} hint=${s.init.paths.config}>
        <button class="btn" onClick=${() => invoke('logs_open').catch((e) => toast(String(e), { kind: 'warn' }))}>
          <${Icon} name="folder" />${t('activity.openFolder')}</button>
      <//>
    <//>
    <div style="height:8px"></div>`;
}

const tagRe = /^\[([a-z0-9 _.-]+)\]/i;

export function ActivityPage() {
  const s = useStore();
  const box = useRef(null);
  const stick = useRef(true);
  const [filter, setFilter] = useState('all');
  const lines = filter === 'all' ? s.logs : s.logs.filter((l) => matches(l, filter));

  useEffect(() => {
    const el = box.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [s.logs.length, filter]);

  const copy = async () => {
    try {
      await invoke('clipboard_write', { text: lines.join('\n') });
      toast(t('activity.copied'), { kind: 'ok' });
    } catch (e) { toast(String(e), { kind: 'warn' }); }
  };

  const filters = [['all', t('activity.all')], ['app', 'App'], ['p2p', t('activity.network')], ['video', t('activity.video')], ['player', t('activity.player')]];

  return html`
    <div class="page-head">
      <div class="titles"><h1>${t('activity.title')}</h1><div class="subtitle">${t('activity.subtitle')}</div></div>
      <div class="toolbar">
        <button class="btn" onClick=${copy}><${Icon} name="copy" />${t('activity.copy')}</button>
        <button class="btn" onClick=${() => invoke('logs_open').catch((e) => toast(String(e), { kind: 'warn' }))}>
          <${Icon} name="folder" />${t('activity.openFolder')}</button>
      </div>
    </div>
    <div class="chips" style="padding:0 4px 10px">
      ${filters.map(([id, label]) => html`<button class=${'chip' + (filter === id ? ' on' : '')} onClick=${() => setFilter(id)}>${label}</button>`)}
    </div>
    <div class="card">
      <div class="logbox" ref=${box}
        onScroll=${(e) => { const el = e.currentTarget; stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24; }}>
        ${lines.length === 0
          ? html`<div class="ln">${t('activity.empty')}</div>`
          : lines.map((l) => {
              const m = tagRe.exec(l);
              const tag = m ? m[1] : '';
              const cls = 'ln' + (tag === 'p2p' || tag.startsWith('remux') ? ' p2p' : '') + (/error|fail|cannot|could not/i.test(l) ? ' warn' : '');
              return m
                ? html`<div class=${cls}><span class="tag">[${tag}]</span>${l.slice(m[0].length)}</div>`
                : html`<div class=${cls}>${l}</div>`;
            })}
      </div>
    </div>`;
}

function matches(line, filter) {
  const m = tagRe.exec(line);
  const tag = m ? m[1].toLowerCase() : '';
  switch (filter) {
    case 'app': return tag === 'app' || tag === 'state' || tag === 'probe' || tag === 'control';
    case 'p2p': return tag === 'p2p' || tag.startsWith('remux');
    case 'video': return tag === 'run' || tag === 'capture' || tag === 'ffmpeg';
    case 'player': return tag === 'mpv' || tag === 'ipc' || tag === 'pipe';
    default: return true;
  }
}
