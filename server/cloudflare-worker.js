/**
 * Roxy Room — Backend de Tokens LiveKit Cloud em Cloudflare Worker
 *
 * Ideal para produção pública:
 * - URL HTTPS fixa permanente (ex.: https://roxy-room-tokens.SEU-SUBDOMINIO.workers.dev)
 * - Roda na borda da Cloudflare (inclui São Paulo / Brasil), sem "dormir" e sem cold start
 * - Zero dependências externas (assina JWT HS256 com Web Crypto nativo)
 * - Segredos ficam protegidos em `wrangler secret put` (NUNCA no código ou no app)
 */

const ALLOWED_ORIGINS_DEFAULT = [
  'https://app.roxyroom',
  'https://roxyroom.localhost',
  'roxyroom://localhost',
  'https://mariocesarflore.github.io',
  'https://discord.com',
  'https://ptb.discord.com',
  'https://canary.discord.com',
];

function base64UrlEncodeBytes(bytes) {
  let binary = '';
  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function base64UrlEncodeJson(obj) {
  return base64UrlEncodeBytes(new TextEncoder().encode(JSON.stringify(obj)));
}

async function signLiveKitJwt({ apiKey, apiSecret, identity, name, metadata, videoGrant, ttlSeconds = 7200 }) {
  const now = Math.floor(Date.now() / 1000);
  const header = { alg: 'HS256', typ: 'JWT' };
  const payload = {
    iss: apiKey,
    sub: identity,
    name,
    metadata,
    nbf: now - 5,
    exp: now + ttlSeconds,
    video: videoGrant,
  };

  const unsigned = `${base64UrlEncodeJson(header)}.${base64UrlEncodeJson(payload)}`;
  const key = await crypto.subtle.importKey(
    'raw',
    new TextEncoder().encode(apiSecret),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign']
  );
  const sig = new Uint8Array(await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(unsigned)));
  return `${unsigned}.${base64UrlEncodeBytes(sig)}`;
}

function sanitizeRoomCode(raw) {
  const clean = String(raw || '')
    .trim()
    .toUpperCase()
    .replace(/[^A-Z0-9_-]/g, '');
  return clean.length >= 2 && clean.length <= 48 ? clean : '';
}

function sanitizeIdentity(raw) {
  const clean = String(raw || '')
    .trim()
    .replace(/[^a-zA-Z0-9_.:-]/g, '')
    .slice(0, 64);
  if (clean) return clean;
  const rand = new Uint8Array(6);
  crypto.getRandomValues(rand);
  return 'roxy-' + Array.from(rand, (b) => b.toString(16).padStart(2, '0')).join('');
}

function sanitizeName(raw) {
  return String(raw || 'Participante').trim().replace(/[\r\n\t]+/g, ' ').slice(0, 64) || 'Participante';
}

function sanitizeMetadata(input) {
  if (!input || typeof input !== 'object') return '{}';
  const allowedKeys = [
    'client', 'avatarUrl', 'status', 'username', 'discriminator',
    'bannerUrl', 'bannerColor', 'customStatus', 'discordId',
    'role', 'isHost', 'voice', 'spotify',
  ];
  const safe = {};
  for (const key of allowedKeys) {
    if (input[key] !== undefined) safe[key] = input[key];
  }
  const serialized = JSON.stringify(safe);
  return serialized.length <= 8192 ? serialized : JSON.stringify({ client: safe.client || 'roxy-app' });
}

function getCorsHeaders(request, env) {
  const origin = request.headers.get('Origin') || '';
  const configured = String(env.ALLOWED_ORIGINS || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
  const allowList = configured.length ? configured : ALLOWED_ORIGINS_DEFAULT;

  const isLocal = /^http:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/i.test(origin);
  const allowed = !origin || allowList.includes(origin) || isLocal || origin.startsWith('roxyroom://');

  return {
    'Access-Control-Allow-Origin': allowed ? (origin || '*') : allowList[0],
    'Access-Control-Allow-Methods': 'GET, POST, OPTIONS',
    'Access-Control-Allow-Headers': 'Content-Type, Authorization',
    'Access-Control-Max-Age': '600',
    'Vary': 'Origin',
  };
}

function jsonResponse(body, status, corsHeaders) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      'Content-Type': 'application/json; charset=utf-8',
      ...corsHeaders,
    },
  });
}

export default {
  async fetch(request, env) {
    const corsHeaders = getCorsHeaders(request, env);
    const url = new URL(request.url);

    if (request.method === 'OPTIONS') {
      return new Response(null, { status: 204, headers: corsHeaders });
    }

    const configured = Boolean(env.LIVEKIT_URL && env.LIVEKIT_API_KEY && env.LIVEKIT_API_SECRET);

    if (url.pathname === '/api/health' && request.method === 'GET') {
      return jsonResponse(
        {
          ok: true,
          service: 'roxy-room-livekit-worker',
          configured,
          timestamp: new Date().toISOString(),
        },
        200,
        corsHeaders
      );
    }

    if (url.pathname === '/api/token' && request.method === 'POST') {
      if (!configured) {
        return jsonResponse(
          { error: 'Servidor LiveKit não configurado. Defina LIVEKIT_URL, LIVEKIT_API_KEY e LIVEKIT_API_SECRET nos secrets.' },
          503,
          corsHeaders
        );
      }

      let body = {};
      try {
        body = await request.json();
      } catch {
        return jsonResponse({ error: 'JSON inválido.' }, 400, corsHeaders);
      }

      const room = sanitizeRoomCode(body.room || body.roomId);
      if (!room) {
        return jsonResponse({ error: 'Código de sala inválido. Use 2 a 48 caracteres (A-Z, 0-9, _, -).' }, 400, corsHeaders);
      }

      if (env.ROOM_ACCESS_SECRET && body.roomSecret !== env.ROOM_ACCESS_SECRET) {
        return jsonResponse({ error: 'Chave de acesso da sala inválida.' }, 403, corsHeaders);
      }

      const requestedRole = String(body.role || 'participant').toLowerCase();
      const isViewerOnly = requestedRole === 'viewer';
      let canPublish = false;
      if (!isViewerOnly) {
        canPublish = env.PUBLISH_ACCESS_SECRET
          ? body.publishKey === env.PUBLISH_ACCESS_SECRET
          : true;
      }

      const identity = sanitizeIdentity(body.identity || body.peerId);
      const name = sanitizeName(body.name);
      const metadata = sanitizeMetadata({
        ...(body.metadata && typeof body.metadata === 'object' ? body.metadata : {}),
        role: canPublish ? (requestedRole === 'host' ? 'host' : 'publisher') : 'viewer',
      });

      const ttlSeconds = Number(env.TOKEN_TTL_SECONDS || 7200);
      const token = await signLiveKitJwt({
        apiKey: env.LIVEKIT_API_KEY,
        apiSecret: env.LIVEKIT_API_SECRET,
        identity,
        name,
        metadata,
        ttlSeconds,
        videoGrant: {
          room,
          roomJoin: true,
          canSubscribe: true,
          canPublish,
          canPublishData: true,
          canUpdateOwnMetadata: true,
        },
      });

      return jsonResponse(
        {
          token,
          url: env.LIVEKIT_URL,
          room,
          identity,
          name,
          canPublish,
          expiresIn: `${ttlSeconds}s`,
        },
        200,
        corsHeaders
      );
    }

    return jsonResponse({ error: 'Rota não encontrada.' }, 404, corsHeaders);
  },
};
