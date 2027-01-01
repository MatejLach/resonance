'use strict';

const libQ = require('kew');
const fsp = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const { execFile } = require('node:child_process');
const { promisify } = require('node:util');

const execFileAsync = promisify(execFile);

const SERVICE_NAME = 'resonance-bridge.service';
const CONFIG_DIR = '/data/configuration/audio_interface/resonance_bridge';
const ENV_FILE = path.join(CONFIG_DIR, 'bridge.env');
const TOKEN_FILE = path.join(CONFIG_DIR, 'bridge.token');
const POLL_INTERVAL_MS = 1500;
const HTTP_TIMEOUT_MS = 1200;
const VOLATILE_STOP_ECHO_GUARD_MS = 2500;

function toKew(promise) {
  const defer = libQ.defer();
  Promise.resolve(promise).then(
    (value) => defer.resolve(value),
    (err) => defer.reject(err)
  );
  return defer.promise;
}

function sanitizePort(raw, fallback) {
  const n = Number(raw);
  if (Number.isInteger(n) && n >= 1 && n <= 65535) {
    return n;
  }
  return fallback;
}

function shellEscapeEnvValue(val) {
  return String(val).replace(/\\/g, '\\\\').replace(/"/g, '\\"').replace(/\r?\n/g, ' ');
}

function normalizeAlsaDevice(raw) {
  if (!raw || typeof raw !== 'string') {
    return '';
  }
  const trimmed = raw.trim();
  if (!trimmed || trimmed === 'softvolume' || trimmed === 'default') {
    return '';
  }
  if (/^(?:plughw|hw):[A-Za-z0-9_.-]+(,[0-9]+)?$/.test(trimmed)) {
    return trimmed.replace(/^plughw:/, 'hw:');
  }
  if (/^[0-9]+$/.test(trimmed)) {
    return `hw:${trimmed},0`;
  }
  if (/^[0-9]+,[0-9]+$/.test(trimmed)) {
    return `hw:${trimmed}`;
  }
  return '';
}

async function runSystemctl(args) {
  try {
    const { stdout } = await execFileAsync('sudo', ['/bin/systemctl', ...args], {
      timeout: 15000,
    });
    return stdout;
  } catch (err) {
    const detail = err?.stderr?.trim() || err?.message || String(err);
    throw new Error(`systemctl ${args.join(' ')} failed: ${detail}`);
  }
}

async function bridgeHttpRequest(port, method, reqPath, token) {
  const headers = { Accept: 'application/json' };
  if (token) {
    headers.Authorization = `Bearer ${token}`;
  }
  const resp = await fetch(`http://127.0.0.1:${port}${reqPath}`, {
    method,
    headers,
    signal: AbortSignal.timeout(HTTP_TIMEOUT_MS),
  });
  const text = await resp.text();
  if (!resp.ok) {
    throw new Error(`HTTP ${resp.status}: ${text}`);
  }
  if (!text) {
    return {};
  }
  try {
    return JSON.parse(text);
  } catch {
    return {};
  }
}

class ControllerResonanceBridge {
  constructor(context) {
    this.context = context;
    this.commandRouter = this.context.coreCommand;
    this.logger = this.context.logger;
    this.configManager = this.context.configManager;
    this.config = new (require('v-conf'))();

    this.pollTimer = null;
    this.pollInFlight = false;
    this.isVolatileActive = false;
    this.volatileEnteredAt = 0;
    this.activeDeviceId = null;
    this.lastStateKey = '';
    this.alsaCallbackRegistered = false;
  }

  onVolumioStart() {
    const configFile = this.commandRouter.pluginManager.getConfigurationFile(
      this.context,
      'config.json'
    );
    this.config.loadFile(configFile);
    return libQ.resolve();
  }

  getConfigurationFiles() {
    return ['config.json'];
  }

  onStart() {
    this.registerAlsaWatcher();
    return toKew(
      (async () => {
        try {
          await this.writeRuntimeConfigAndRestart();
          this.startStatePolling();
          this.logger.info('[ResonanceBridge] Started resonance-bridge RASP service');
        } catch (err) {
          this.logger.error(`[ResonanceBridge] Failed to start: ${err.message}`);
          throw err;
        }
      })()
    );
  }

  onStop() {
    this.stopStatePolling();
    this.leaveVolatileMode();
    return toKew(
      (async () => {
        try {
          await runSystemctl(['stop', SERVICE_NAME]);
          this.logger.info('[ResonanceBridge] Stopped resonance-bridge service');
        } catch (err) {
          this.logger.warn(`[ResonanceBridge] Stop warning: ${err.message}`);
        }
      })()
    );
  }

  onRestart() {
    return toKew(this.writeRuntimeConfigAndRestart());
  }

  registerAlsaWatcher() {
    if (this.alsaCallbackRegistered) {
      return;
    }
    try {
      if (typeof this.commandRouter.sharedVars?.registerCallback === 'function') {
        this.commandRouter.sharedVars.registerCallback('alsa.outputdevice', () => {
          const customDev = String(this.config.get('custom_device', '') || '').trim();
          if (this.config.get('direct_hw_only', true) && !customDev) {
            this.logger.info(
              '[ResonanceBridge] Volumio ALSA output device changed; restarting resonance-bridge'
            );
            this.writeRuntimeConfigAndRestart().catch((err) => {
              this.logger.error(`[ResonanceBridge] ALSA reload failed: ${err.message}`);
            });
          }
        });
        this.alsaCallbackRegistered = true;
      }
    } catch (err) {
      this.logger.warn(`[ResonanceBridge] Could not register ALSA watcher: ${err.message}`);
    }
  }

  resolvePlayerName() {
    const configured = String(this.config.get('friendly_name', '') || '').trim();
    if (configured) {
      return configured;
    }
    try {
      const sysName = this.commandRouter.sharedVars?.get('system.name');
      if (sysName && String(sysName).trim()) {
        return `${String(sysName).trim()} (Volumio)`;
      }
    } catch {
      // Fall through to hostname.
    }
    return `${os.hostname()} (Volumio)`;
  }

  async resolveTargetAlsaDevice() {
    const custom = normalizeAlsaDevice(this.config.get('custom_device', ''));
    if (custom) {
      return custom;
    }
    if (!this.config.get('direct_hw_only', true)) {
      return '';
    }

    let rawDevice = '';
    try {
      rawDevice = this.commandRouter.sharedVars?.get('alsa.outputdevice') || '';
    } catch {
      // Fall through to alsa_controller plugin query.
    }
    if (!rawDevice || rawDevice === 'softvolume') {
      try {
        rawDevice =
          this.commandRouter.executeOnPlugin(
            'audio_interface',
            'alsa_controller',
            'getConfigParam',
            'outputdevice'
          ) || '';
      } catch {
        rawDevice = '';
      }
    }

    if (rawDevice === 'softvolume') {
      try {
        const alsaCfgPath = '/data/configuration/audio_interface/alsa_controller/config.json';
        const rawJson = await fsp.readFile(alsaCfgPath, 'utf8');
        const parsed = JSON.parse(rawJson);
        if (parsed?.outputdevice?.value && parsed.outputdevice.value !== 'softvolume') {
          rawDevice = String(parsed.outputdevice.value);
        } else {
          rawDevice = '';
        }
      } catch {
        rawDevice = '';
      }
    }

    return normalizeAlsaDevice(String(rawDevice || ''));
  }

  async writeRuntimeConfigAndRestart() {
    await fsp.mkdir(CONFIG_DIR, { recursive: true, mode: 0o750 });

    const friendlyName = this.resolvePlayerName();
    const bindAddress = String(this.config.get('bind_address', '0.0.0.0') || '0.0.0.0').trim();
    const httpPort = sanitizePort(this.config.get('http_port', 8766), 8766);
    const raspPort = sanitizePort(this.config.get('rasp_port', 8768), 8768);
    const enableMdns = Boolean(this.config.get('enable_mdns', true));
    const authToken = String(this.config.get('auth_token', '') || '').trim();
    const alsaDevice = await this.resolveTargetAlsaDevice();

    let tokenFilePath = '';
    if (authToken) {
      await fsp.writeFile(TOKEN_FILE, `${authToken}\n`, { mode: 0o600 });
      try {
        await fsp.chmod(TOKEN_FILE, 0o600);
      } catch {
        // Ignore if permissions are already restricted.
      }
      tokenFilePath = TOKEN_FILE;
    } else {
      try {
        await fsp.unlink(TOKEN_FILE);
      } catch {
        // Ignore ENOENT or cleanup errors when no token file exists.
      }
    }

    const envLines = [
      `RESONANCE_BRIDGE_NAME="${shellEscapeEnvValue(friendlyName)}"`,
      `RESONANCE_BRIDGE_BIND="${shellEscapeEnvValue(bindAddress)}"`,
      `RESONANCE_BRIDGE_PORT="${httpPort}"`,
      `RESONANCE_BRIDGE_RASP_PORT="${raspPort}"`,
      `RESONANCE_BRIDGE_DEVICE="${shellEscapeEnvValue(alsaDevice)}"`,
      `RESONANCE_BRIDGE_NO_MDNS="${enableMdns ? '0' : '1'}"`,
      `RESONANCE_BRIDGE_TOKEN_FILE="${shellEscapeEnvValue(tokenFilePath)}"`,
    ];
    await fsp.writeFile(ENV_FILE, `${envLines.join('\n')}\n`, { mode: 0o640 });

    this.logger.info(
      `[ResonanceBridge] Configured name="${friendlyName}" http=${httpPort} rasp=${raspPort} device=${alsaDevice || 'all'}`
    );

    await runSystemctl(['restart', SERVICE_NAME]);
  }

  startStatePolling() {
    this.stopStatePolling();
    this.pollTimer = setInterval(() => {
      void this.pollBridgePlaybackState();
    }, POLL_INTERVAL_MS);
  }

  stopStatePolling() {
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  async pollBridgePlaybackState() {
    if (this.pollInFlight) {
      return;
    }
    this.pollInFlight = true;

    const port = sanitizePort(this.config.get('http_port', 8766), 8766);
    const token = String(this.config.get('auth_token', '') || '').trim();

    try {
      const devices = await bridgeHttpRequest(port, 'GET', '/api/v1/devices', token);
      if (!Array.isArray(devices) || devices.length === 0) {
        this.leaveVolatileMode();
        return;
      }

      const results = await Promise.all(
        devices.map(async (dev) => {
          try {
            const st = await bridgeHttpRequest(
              port,
              'GET',
              `/api/v1/devices/${encodeURIComponent(dev.id)}/state`,
              token
            );
            return { dev, st };
          } catch {
            return null;
          }
        })
      );

      const playing = results.find((entry) => {
        const status = String(entry?.st?.status || '').toLowerCase();
        return status === 'playing' || status === 'buffering' || status === 'paused';
      });

      if (playing) {
        this.activeDeviceId = playing.dev.id;
        this.enterOrUpdateVolatileMode(playing.dev, playing.st);
      } else if (this.isVolatileActive) {
        this.activeDeviceId = null;
        this.leaveVolatileMode();
      }
    } catch {
      // Service may be restarting; leave existing state alone until reachable.
    } finally {
      this.pollInFlight = false;
    }
  }

  enterOrUpdateVolatileMode(dev, st) {
    const sm = this.commandRouter.stateMachine;
    if (!sm) {
      return;
    }

    if (!this.isVolatileActive) {
      this.isVolatileActive = true;
      this.volatileEnteredAt = Date.now();
      this.logger.info(`[ResonanceBridge] Taking Volumio volatile state for ${dev.name}`);
      try {
        if (typeof sm.setVolatile === 'function') {
          sm.setVolatile({
            service: 'resonance_bridge',
            callback: this.onVolumioVolatileStop.bind(this),
          });
        }
      } catch (err) {
        this.logger.warn(`[ResonanceBridge] setVolatile failed: ${err.message}`);
      }
    }

    const sp = st.signal_path ?? null;
    const rateHz = sp?.hardware_clock_rate_hz ?? 0;
    const bitDepth = sp?.output_format?.bit_depth ?? 0;
    const rawStatus = String(st.status || '').toLowerCase();
    const statusStr =
      rawStatus === 'paused' ? 'pause' : rawStatus === 'stopped' ? 'stop' : 'play';
    const samplerate = rateHz ? `${(rateHz / 1000).toFixed(1).replace(/\.0$/, '')} kHz` : '';
    const bitdepth = bitDepth ? `${bitDepth} bit` : '';
    const stateKey = `${statusStr}|${samplerate}|${bitdepth}|${dev.name}`;

    if (stateKey !== this.lastStateKey) {
      this.lastStateKey = stateKey;
      const volatileState = {
        status: statusStr,
        service: 'resonance_bridge',
        title: 'Resonance RASP Stream',
        artist: dev.name || 'Resonance Bridge',
        album: 'Resonance Core',
        albumart: '/albumart',
        trackType: 'RASP',
        samplerate,
        bitdepth,
        channels: sp?.output_format?.channels ?? 2,
        seek: Number(st.position_ms || 0),
        duration: Math.round(Number(st.duration_ms || 0) / 1000),
        volatile: true,
      };
      try {
        this.commandRouter.servicePushState(volatileState, 'resonance_bridge');
      } catch (err) {
        this.logger.warn(`[ResonanceBridge] servicePushState failed: ${err.message}`);
      }
    }
  }

  leaveVolatileMode() {
    if (!this.isVolatileActive) {
      return;
    }
    this.isVolatileActive = false;
    this.lastStateKey = '';
    try {
      const sm = this.commandRouter.stateMachine;
      if (typeof sm?.unsetVolatile === 'function') {
        sm.unsetVolatile();
      }
    } catch (err) {
      this.logger.warn(`[ResonanceBridge] unsetVolatile failed: ${err.message}`);
    }
  }

  onVolumioVolatileStop() {
    const elapsed = Date.now() - this.volatileEnteredAt;
    if (elapsed < VOLATILE_STOP_ECHO_GUARD_MS) {
      this.logger.debug(
        `[ResonanceBridge] Ignoring Volumio post-setVolatile stop echo (${elapsed} ms)`
      );
      return libQ.resolve();
    }

    this.logger.info(
      '[ResonanceBridge] Volumio requested source switch/stop; releasing ALSA hardware DAC immediately'
    );
    const devId = this.activeDeviceId;
    this.activeDeviceId = null;
    this.isVolatileActive = false;
    this.lastStateKey = '';

    if (!devId) {
      return libQ.resolve();
    }

    const port = sanitizePort(this.config.get('http_port', 8766), 8766);
    const token = String(this.config.get('auth_token', '') || '').trim();

    return toKew(
      (async () => {
        try {
          await bridgeHttpRequest(
            port,
            'POST',
            `/api/v1/devices/${encodeURIComponent(devId)}/stop`,
            token
          );
        } catch (err) {
          this.logger.warn(`[ResonanceBridge] Stop handoff warning: ${err.message}`);
        }
      })()
    );
  }

  getUIConfig() {
    const defer = libQ.defer();
    const langCode = this.commandRouter.sharedVars.get('language_code');

    this.commandRouter
      .i18nJson(
        path.join(__dirname, 'i18n', `strings_${langCode}.json`),
        path.join(__dirname, 'i18n', 'strings_en.json'),
        path.join(__dirname, 'UIConfig.json')
      )
      .then((uiconf) => {
        const content = uiconf.sections[0].content;
        content[0].value = this.config.get('friendly_name', '');
        content[1].value = Boolean(this.config.get('direct_hw_only', true));
        content[2].value = this.config.get('custom_device', '');
        content[3].value = sanitizePort(this.config.get('http_port', 8766), 8766);
        content[4].value = sanitizePort(this.config.get('rasp_port', 8768), 8768);
        content[5].value = Boolean(this.config.get('enable_mdns', true));
        content[6].value = this.config.get('auth_token', '');
        defer.resolve(uiconf);
      })
      .fail((err) => {
        defer.reject(new Error(err));
      });

    return defer.promise;
  }

  async loadI18nStrings() {
    const langCode = String(this.commandRouter.sharedVars?.get('language_code') || 'en').trim();
    const candidates = [
      path.join(__dirname, 'i18n', `strings_${langCode}.json`),
      path.join(__dirname, 'i18n', 'strings_en.json'),
    ];
    for (const filePath of candidates) {
      try {
        const parsed = JSON.parse(await fsp.readFile(filePath, 'utf8'));
        if (parsed?.RESONANCE_BRIDGE) {
          return parsed.RESONANCE_BRIDGE;
        }
      } catch {
        // Fall through to English default.
      }
    }
    return {};
  }

  saveSettings(data) {
    const friendlyName = String(data.friendly_name || '').trim();
    const directHwOnly = Boolean(data.direct_hw_only);
    const customDevice = String(data.custom_device || '').trim();
    const httpPort = sanitizePort(data.http_port, 8766);
    const raspPort = sanitizePort(data.rasp_port, 8768);
    const enableMdns = Boolean(data.enable_mdns);
    const authToken = String(data.auth_token || '').trim();

    this.config.set('friendly_name', friendlyName);
    this.config.set('direct_hw_only', directHwOnly);
    this.config.set('custom_device', customDevice);
    this.config.set('http_port', httpPort);
    this.config.set('rasp_port', raspPort);
    this.config.set('enable_mdns', enableMdns);
    this.config.set('auth_token', authToken);

    return toKew(
      (async () => {
        const strings = await this.loadI18nStrings();
        const title = strings.PAGE_TITLE || 'Resonance Bridge (RASP)';
        try {
          await this.writeRuntimeConfigAndRestart();
          this.commandRouter.pushToastMessage(
            'success',
            title,
            strings.SAVE_SUCCESS || 'Resonance Bridge settings saved and service restarted.'
          );
        } catch (err) {
          this.logger.error(`[ResonanceBridge] saveSettings error: ${err.message}`);
          this.commandRouter.pushToastMessage(
            'error',
            title,
            `${strings.SAVE_ERROR || 'Failed to save Resonance Bridge settings.'} (${err.message})`
          );
          throw err;
        }
      })()
    );
  }

  getLabelForSelect(options, key) {
    return options.find((opt) => opt.value === key)?.label ?? 'Unknown';
  }
}

module.exports = ControllerResonanceBridge;
