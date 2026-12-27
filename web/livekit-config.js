'use strict';

/**
 * Configuração pública do cliente Roxy Room para o backend de tokens LiveKit Cloud.
 * IMPORTANTE: NUNCA coloque LIVEKIT_API_KEY ou LIVEKIT_API_SECRET neste arquivo!
 * Este arquivo contém apenas a URL pública do backend de tokens (ex.: Fly.io região gru).
 */
(function () {
  function safeGet(key) {
    try { return localStorage.getItem(key); } catch { return null; }
  }

  function getQueryParam(name) {
    try {
      const p = new URLSearchParams(window.location.search);
      return p.get(name) || '';
    } catch {
      return '';
    }
  }

  function normalizeBaseUrl(raw) {
    return String(raw || '').trim().replace(/\/+$/, '');
  }

  // Prioridade: query string (?backend=...) -> variável global -> localStorage -> padrão local
  const queryBackend = normalizeBaseUrl(getQueryParam('backend') || getQueryParam('tokenServer'));
  if (queryBackend) {
    try { localStorage.setItem('roxy-livekit-backend', queryBackend); } catch {}
  }

  const defaultBackend = 'https://roxy-room-tokens.mariocesar77866.workers.dev';
  const configuredBackend = normalizeBaseUrl(
    queryBackend ||
    window.ROXY_LIVEKIT_BACKEND ||
    safeGet('roxy-livekit-backend') ||
    defaultBackend
  );

  window.ROXY_LIVEKIT_CONFIG = {
    tokenServerUrl: configuredBackend,
    // Opcionais (podem ser passados via localStorage caso o servidor exija senha de sala/publicação)
    getRoomSecret: () => safeGet('roxy-room-secret') || '',
    getPublishKey: () => safeGet('roxy-publish-key') || '',
    setTokenServerUrl(url) {
      const clean = normalizeBaseUrl(url);
      if (clean) {
        try { localStorage.setItem('roxy-livekit-backend', clean); } catch {}
        this.tokenServerUrl = clean;
      }
      return this.tokenServerUrl;
    },
  };
})();
