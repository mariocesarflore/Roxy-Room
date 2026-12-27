'use strict';

/**
 * RoxyLiveKit — Adaptador compartilhado para LiveKit Cloud (SFU).
 * Centraliza:
 * - Solicitação segura de token JWT ao backend (`POST /api/token`)
 * - Configuração de ultra-baixa latência (H.264 hardware, single encode / sem simulcast desnecessário,
 *   maintain-framerate, playoutDelayHint=0, jitterBufferTarget=0)
 * - Áudio de sistema estéreo de alta fidelidade (sem DTX/AEC/NS/AGC)
 * - Parsing seguro de metadata de participantes e mensagens de dados
 */
(function () {
  const LIVEKIT_CDN_FALLBACK = 'https://cdn.jsdelivr.net/npm/livekit-client@2.9.2/dist/livekit-client.umd.min.js';

  function getSDK() {
    return window.LivekitClient || window.livekit || null;
  }

  async function ensureSDK() {
    const existing = getSDK();
    if (existing) return existing;

    return new Promise((resolve, reject) => {
      const script = document.createElement('script');
      script.src = LIVEKIT_CDN_FALLBACK;
      script.async = true;
      script.crossOrigin = 'anonymous';
      script.onload = () => {
        const sdk = getSDK();
        if (sdk) resolve(sdk);
        else reject(new Error('LiveKit SDK carregado mas global LivekitClient não encontrado.'));
      };
      script.onerror = () => {
        reject(new Error('Falha ao carregar livekit-client SDK. Verifique sua conexão ou adicione livekit-client.umd.min.js em web/.'));
      };
      document.head.appendChild(script);
    });
  }

  function getTokenServerUrl() {
    const cfg = window.ROXY_LIVEKIT_CONFIG;
    if (cfg && cfg.tokenServerUrl) return cfg.tokenServerUrl.replace(/\/+$/, '');
    try {
      const stored = localStorage.getItem('roxy-livekit-backend');
      if (stored) return stored.trim().replace(/\/+$/, '');
    } catch {}
    return 'https://roxy-room-tokens.mariocesar77866.workers.dev';
  }

  async function fetchToken({ room, identity, name, role = 'participant', metadata = {}, roomSecret = '', publishKey = '' }) {
    const baseUrl = getTokenServerUrl();
    const cfg = window.ROXY_LIVEKIT_CONFIG;

    const payload = {
      room,
      identity,
      name,
      role,
      metadata,
      roomSecret: roomSecret || (cfg?.getRoomSecret?.() || ''),
      publishKey: publishKey || (cfg?.getPublishKey?.() || ''),
    };

    const res = await fetch(`${baseUrl}/api/token`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    });

    let data = null;
    try {
      data = await res.json();
    } catch {
      data = null;
    }

    if (!res.ok) {
      const msg = data?.error || `Erro HTTP ${res.status} ao obter token LiveKit`;
      throw new Error(msg);
    }

    if (!data?.token || !data?.url) {
      throw new Error('Resposta inválida do servidor de tokens LiveKit (token/url ausentes).');
    }

    return data;
  }

  function applyLowLatencyReceiver(receiver) {
    if (!receiver) return;
    try {
      if ('playoutDelayHint' in receiver) receiver.playoutDelayHint = 0;
      if ('jitterBufferTarget' in receiver) receiver.jitterBufferTarget = 0;
    } catch {}
  }

  function applyLowLatencyToRoom(room) {
    try {
      const pc = room?.engine?.pcManager?.subscriber?.pc;
      if (!pc) return;
      pc.getReceivers().forEach(applyLowLatencyReceiver);
    } catch {}
  }

  function parseParticipantMetadata(raw) {
    if (!raw || typeof raw !== 'string') return {};
    try {
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === 'object' ? parsed : {};
    } catch {
      return {};
    }
  }

  function generateIdentity(prefix = 'roxy') {
    if (window.crypto && typeof window.crypto.randomUUID === 'function') {
      return `${prefix}-${window.crypto.randomUUID().slice(0, 12)}`;
    }
    return `${prefix}-${Math.random().toString(36).slice(2, 10)}${Date.now().toString(36).slice(-4)}`;
  }

  /**
   * Opções padrão para a Room LiveKit priorizando baixa latência e baixo uso de CPU/RAM.
   * - adaptiveStream: false -> evita downgrade automático desnecessário de qualidade
   * - dynacast: false -> com simulcast desabilitado no transmissor, reduz sinalização/overhead
   */
  function createRoomOptions() {
    return {
      adaptiveStream: false,
      dynacast: false,
      stopLocalTrackOnUnpublish: true,
      disconnectOnPageLeave: true,
      reconnectPolicy: {
        nextRetryDelayInMs(context) {
          if (context.retryCount >= 12) return null;
          return Math.min(500 * Math.pow(1.4, context.retryCount), 5000);
        },
      },
      webAudioMix: false,
    };
  }

  /**
   * Constrói opções de publicação de vídeo para encoder único (single encode).
   * O computador que transmite codifica UMA vez (preferindo H.264 acelerado por GPU)
   * e o LiveKit SFU distribui para todos os espectadores sem recodificar.
   */
  function buildVideoPublishOptions({ source, fps = 60, maxBitrate = 8000000 }) {
    const safeFps = Math.max(15, Math.min(60, Number(fps) || 60));
    const safeBitrate = Math.max(500000, Number(maxBitrate) || 8000000);
    return {
      source,
      name: source === 'camera' ? 'camera' : 'screen',
      videoCodec: 'h264',
      // Sem simulcast: evita codificar 2-3 camadas simultâneas no PC de quem transmite (menos CPU/RAM/GPU!)
      simulcast: false,
      degradationPreference: 'maintain-framerate',
      videoEncoding: {
        maxBitrate: safeBitrate,
        maxFramerate: safeFps,
        priority: 'high',
      },
    };
  }

  /**
   * Constrói opções de publicação de áudio estéreo fiel para som do sistema / jogos.
   */
  function buildAudioPublishOptions({ source, maxBitrate = 128000 }) {
    return {
      source,
      name: 'screen-audio',
      dtx: false,
      red: true,
      forceStereo: true,
      audioPreset: {
        maxBitrate,
      },
    };
  }

  /**
   * Envia mensagem JSON leve pelo DataChannel do SFU LiveKit (substitui mesh dataConn).
   */
  async function publishData(room, payload, { reliable = true, destinationIdentities } = {}) {
    if (!room || !room.localParticipant) return;
    try {
      const encoded = new TextEncoder().encode(JSON.stringify(payload));
      const opts = { reliable };
      if (Array.isArray(destinationIdentities) && destinationIdentities.length > 0) {
        opts.destinationIdentities = destinationIdentities;
      }
      await room.localParticipant.publishData(encoded, opts);
    } catch (e) {
      console.warn('[LiveKit] Falha ao enviar data message:', e);
    }
  }

  window.RoxyLiveKit = {
    getSDK,
    ensureSDK,
    getTokenServerUrl,
    fetchToken,
    applyLowLatencyReceiver,
    applyLowLatencyToRoom,
    parseParticipantMetadata,
    generateIdentity,
    createRoomOptions,
    buildVideoPublishOptions,
    buildAudioPublishOptions,
    publishData,
  };
})();
