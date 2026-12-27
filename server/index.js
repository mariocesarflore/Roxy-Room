import 'dotenv/config';
import express from 'express';
import cors from 'cors';
import rateLimit from 'express-rate-limit';
import crypto from 'node:crypto';
import { AccessToken, RoomServiceClient } from 'livekit-server-sdk';

const PORT = Number(process.env.PORT || 3001);
const LIVEKIT_URL = (process.env.LIVEKIT_URL || '').trim();
const LIVEKIT_API_KEY = (process.env.LIVEKIT_API_KEY || '').trim();
const LIVEKIT_API_SECRET = (process.env.LIVEKIT_API_SECRET || '').trim();
const SERVER_REGION = (process.env.SERVER_REGION || 'gru').trim();
const TOKEN_TTL = (process.env.TOKEN_TTL || '2h').trim();

const ROOM_ACCESS_SECRET = (process.env.ROOM_ACCESS_SECRET || '').trim();
const PUBLISH_ACCESS_SECRET = (process.env.PUBLISH_ACCESS_SECRET || '').trim();
const ADMIN_API_KEY = (process.env.ADMIN_API_KEY || '').trim();
const ALLOW_CLIENT_PUBLISH_DEFAULT =
  String(process.env.ALLOW_CLIENT_PUBLISH_DEFAULT ?? 'true').toLowerCase() !== 'false';

const ALLOWED_ORIGINS = (process.env.ALLOWED_ORIGINS || '')
  .split(',')
  .map((s) => s.trim())
  .filter(Boolean);

const isConfigured = Boolean(LIVEKIT_URL && LIVEKIT_API_KEY && LIVEKIT_API_SECRET);

if (!isConfigured) {
  console.warn(
    '[RoxyRoom Server] AVISO: LIVEKIT_URL, LIVEKIT_API_KEY ou LIVEKIT_API_SECRET não estão configurados. ' +
      'Copie .env.example para .env e preencha suas credenciais do LiveKit Cloud.'
  );
}

// RoomServiceClient usa URL HTTP(S) derivada de wss://
function toHttpUrl(wsUrl) {
  if (!wsUrl) return '';
  if (wsUrl.startsWith('wss://')) return 'https://' + wsUrl.slice(6);
  if (wsUrl.startsWith('ws://')) return 'http://' + wsUrl.slice(5);
  return wsUrl;
}

const roomService = isConfigured
  ? new RoomServiceClient(toHttpUrl(LIVEKIT_URL), LIVEKIT_API_KEY, LIVEKIT_API_SECRET)
  : null;

const app = express();
app.disable('x-powered-by');
app.set('trust proxy', 1);

app.use(express.json({ limit: '64kb' }));

// CORS restrito às origens conhecidas (WebView2, GitHub Pages, Discord, localhost)
app.use(
  cors({
    origin(origin, callback) {
      // Permite requisições sem Origin (ex.: health check, curl, apps nativos)
      if (!origin) return callback(null, true);
      if (ALLOWED_ORIGINS.length === 0) return callback(null, true);
      if (ALLOWED_ORIGINS.includes(origin)) return callback(null, true);
      // Permite origens locais de desenvolvimento (http://127.0.0.1:* ou http://localhost:*)
      if (/^http:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/i.test(origin)) {
        return callback(null, true);
      }
      // Permite app.roxyroom (WebView2 C++) e roxyroom:// (WebView2 Rust)
      if (
        origin === 'https://app.roxyroom' ||
        origin === 'https://roxyroom.localhost' ||
        origin.startsWith('roxyroom://')
      ) {
        return callback(null, true);
      }
      return callback(new Error('Origem não autorizada pelo CORS: ' + origin));
    },
    methods: ['GET', 'POST', 'DELETE', 'OPTIONS'],
    allowedHeaders: ['Content-Type', 'Authorization', 'X-Admin-Key'],
    maxAge: 600,
  })
);

// Rate limiting contra abuso na emissão de tokens
const tokenLimiter = rateLimit({
  windowMs: 60 * 1000,
  max: 45,
  standardHeaders: true,
  legacyHeaders: false,
  message: { error: 'Muitas requisições de token. Tente novamente em instantes.' },
});

const apiLimiter = rateLimit({
  windowMs: 60 * 1000,
  max: 120,
  standardHeaders: true,
  legacyHeaders: false,
});

app.use('/api/', apiLimiter);

// Helpers de validação e comparação segura
function safeEqual(a, b) {
  const bufA = Buffer.from(String(a || ''));
  const bufB = Buffer.from(String(b || ''));
  if (bufA.length !== bufB.length) return false;
  return crypto.timingSafeEqual(bufA, bufB);
}

function sanitizeRoomCode(raw) {
  const clean = String(raw || '')
    .trim()
    .toUpperCase()
    .replace(/[^A-Z0-9_-]/g, '');
  if (clean.length < 2 || clean.length > 48) return '';
  return clean;
}

function sanitizeIdentity(raw) {
  const clean = String(raw || '')
    .trim()
    .replace(/[^a-zA-Z0-9_.:-]/g, '')
    .slice(0, 64);
  if (clean) return clean;
  return 'roxy-' + crypto.randomBytes(6).toString('hex');
}

function sanitizeName(raw) {
  return String(raw || 'Participante')
    .trim()
    .replace(/[\r\n\t]+/g, ' ')
    .slice(0, 64) || 'Participante';
}

function sanitizeMetadata(input) {
  if (!input || typeof input !== 'object') return '{}';
  const safe = {};
  const allowedKeys = [
    'client',
    'avatarUrl',
    'status',
    'username',
    'discriminator',
    'bannerUrl',
    'bannerColor',
    'customStatus',
    'discordId',
    'role',
    'isHost',
    'voice',
    'spotify',
  ];
  for (const key of allowedKeys) {
    if (input[key] !== undefined) {
      safe[key] = input[key];
    }
  }
  const serialized = JSON.stringify(safe);
  // Limite conservador para metadata do LiveKit (~8 KB)
  return serialized.length <= 8192 ? serialized : JSON.stringify({ client: safe.client || 'roxy-app' });
}

function requireAdmin(req, res, next) {
  if (!ADMIN_API_KEY) {
    return res.status(403).json({ error: 'Endpoints administrativos desabilitados (ADMIN_API_KEY não configurada).' });
  }
  const key = req.header('X-Admin-Key') || '';
  if (!safeEqual(key, ADMIN_API_KEY)) {
    return res.status(401).json({ error: 'Chave administrativa inválida.' });
  }
  return next();
}

// Health check público (nunca expõe segredos)
app.get('/api/health', (_req, res) => {
  res.json({
    ok: true,
    service: 'roxy-room-livekit-server',
    region: SERVER_REGION,
    configured: isConfigured,
    requiresRoomSecret: Boolean(ROOM_ACCESS_SECRET),
    requiresPublishSecret: Boolean(PUBLISH_ACCESS_SECRET),
    timestamp: new Date().toISOString(),
  });
});

// Emissão segura de token LiveKit
app.post('/api/token', tokenLimiter, async (req, res) => {
  try {
    if (!isConfigured) {
      return res.status(503).json({
        error: 'Servidor LiveKit não configurado. Defina LIVEKIT_URL, LIVEKIT_API_KEY e LIVEKIT_API_SECRET.',
      });
    }

    const body = req.body || {};
    const room = sanitizeRoomCode(body.room || body.roomId);
    if (!room) {
      return res.status(400).json({ error: 'Código de sala inválido. Use 2 a 48 caracteres (A-Z, 0-9, _, -).' });
    }

    // Validação opcional de senha/segredo para entrar na sala
    if (ROOM_ACCESS_SECRET && !safeEqual(body.roomSecret, ROOM_ACCESS_SECRET)) {
      return res.status(403).json({ error: 'Chave de acesso da sala inválida.' });
    }

    const requestedRole = String(body.role || 'participant').toLowerCase();
    const isViewerOnly = requestedRole === 'viewer';

    // Controle de permissão para publicar mídia (vídeo/áudio)
    let canPublish = false;
    if (!isViewerOnly) {
      if (PUBLISH_ACCESS_SECRET) {
        canPublish = safeEqual(body.publishKey, PUBLISH_ACCESS_SECRET);
      } else {
        canPublish = ALLOW_CLIENT_PUBLISH_DEFAULT;
      }
    }

    const identity = sanitizeIdentity(body.identity || body.peerId);
    const name = sanitizeName(body.name);

    const metadataObj = {
      ...(body.metadata && typeof body.metadata === 'object' ? body.metadata : {}),
      role: canPublish ? (requestedRole === 'host' ? 'host' : 'publisher') : 'viewer',
    };
    const metadata = sanitizeMetadata(metadataObj);

    const token = new AccessToken(LIVEKIT_API_KEY, LIVEKIT_API_SECRET, {
      identity,
      name,
      metadata,
      ttl: TOKEN_TTL,
    });

    token.addGrant({
      room,
      roomJoin: true,
      canSubscribe: true,
      canPublish,
      // Permite enviar mensagens leves de presença/estado via DataChannel do SFU
      canPublishData: true,
      // Permite atualizar próprio nome/status/avatar em tempo real
      canUpdateOwnMetadata: true,
    });

    const jwt = await token.toJwt();

    return res.json({
      token: jwt,
      url: LIVEKIT_URL,
      room,
      identity,
      name,
      canPublish,
      region: SERVER_REGION,
      expiresIn: TOKEN_TTL,
    });
  } catch (err) {
    console.error('[RoxyRoom Server] Erro ao gerar token:', err);
    return res.status(500).json({ error: 'Falha interna ao gerar token de acesso.' });
  }
});

// Lista participantes de uma sala (uso administrativo)
app.get('/api/rooms/:room/participants', requireAdmin, async (req, res) => {
  try {
    if (!roomService) {
      return res.status(503).json({ error: 'RoomService indisponível.' });
    }
    const room = sanitizeRoomCode(req.params.room);
    if (!room) return res.status(400).json({ error: 'Sala inválida.' });

    const participants = await roomService.listParticipants(room);
    res.json({
      room,
      count: participants.length,
      participants: participants.map((p) => ({
        identity: p.identity,
        name: p.name,
        state: p.state,
        joinedAt: p.joinedAt,
        canPublish: p.permission?.canPublish ?? false,
      })),
    });
  } catch (err) {
    console.error('[RoxyRoom Server] Erro ao listar participantes:', err);
    res.status(500).json({ error: 'Falha ao consultar participantes da sala.' });
  }
});

// Encerra e limpa uma sala manualmente (uso administrativo)
app.delete('/api/rooms/:room', requireAdmin, async (req, res) => {
  try {
    if (!roomService) {
      return res.status(503).json({ error: 'RoomService indisponível.' });
    }
    const room = sanitizeRoomCode(req.params.room);
    if (!room) return res.status(400).json({ error: 'Sala inválida.' });

    await roomService.deleteRoom(room);
    res.json({ ok: true, deleted: room });
  } catch (err) {
    console.error('[RoxyRoom Server] Erro ao encerrar sala:', err);
    res.status(500).json({ error: 'Falha ao encerrar a sala.' });
  }
});

// Tratamento de erro CORS e erros inesperados
app.use((err, _req, res, _next) => {
  if (err && String(err.message || '').includes('CORS')) {
    return res.status(403).json({ error: err.message });
  }
  console.error('[RoxyRoom Server] Erro não tratado:', err);
  return res.status(500).json({ error: 'Erro interno no servidor.' });
});

app.listen(PORT, '0.0.0.0', () => {
  console.log(`[RoxyRoom LiveKit Server] Ativo na porta ${PORT} (região: ${SERVER_REGION})`);
  console.log(`[RoxyRoom LiveKit Server] LiveKit configurado: ${isConfigured ? 'SIM' : 'NÃO'}`);
});
