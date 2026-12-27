# Configuração do LiveKit Cloud (SFU) — Roxy Room

Este guia explica como configurar o **LiveKit Cloud** e o **backend seguro de tokens** para o Roxy Room após a migração de WebRTC P2P (PeerJS) para arquitetura SFU.

---

## 1. Arquitetura

```
┌──────────────────┐         HTTPS POST /api/token         ┌────────────────────────┐
│  App Desktop     │ ────────────────────────────────────► │  Backend de Tokens     │
│  (WebView2)      │ ◄──────────────────────────────────── │  (server/index.js)     │
│  Player Web      │      JWT + URL wss://*.livekit.cloud  │  Guarda API Key/Secret │
│  Plugin Vencord  │                                       └────────────────────────┘
└────────┬─────────┘
         │  WebRTC (1 único upload do transmissor!)
         ▼
┌─────────────────────────────────────────┐
│  LiveKit Cloud (SFU)                    │
│  Encaminha RTP sem decodificar/recodif. │
└────────┬───────────────┬────────────────┘
         │               │
         ▼               ▼
   Espectador 1    Espectador 2..N
```

- **Nenhum segredo** (`LIVEKIT_API_KEY`, `LIVEKIT_API_SECRET`) fica no aplicativo desktop, no frontend, no player web ou no plugin Vencord.
- O transmissor codifica e envia **apenas 1 fluxo** (`simulcast: false`, codec preferencial `H.264`, `maintain-framerate`, até `60 FPS`).
- O áudio do sistema continua vindo do pipeline nativo **C++ WASAPI** (`ws://127.0.0.1:8085`), sem eco e sem perda de qualidade (estéreo, `dtx: false`, `red: true`).
- A renderização e aceleração por GPU (**Direct3D 11**) permanecem intactas.
- O visual, layout, cores, ícones, fontes e controles permanecem 100% iguais.

---

## 2. Criar projeto no LiveKit Cloud

1. Acesse [https://cloud.livekit.io](https://cloud.livekit.io) e crie uma conta / projeto.
2. Em **Settings → Keys**, gere uma nova API Key e anote:
   - `LIVEKIT_URL` (ex.: `wss://seu-projeto.livekit.cloud`)
   - `LIVEKIT_API_KEY`
   - `LIVEKIT_API_SECRET`
3. O LiveKit Cloud roteia automaticamente os participantes para o edge server mais próximo (ex.: **América do Sul / São Paulo**) para manter a menor latência possível para usuários no Brasil.

---

## 3. Executar o backend de tokens localmente

```bash
cd server
cp .env.example .env
# Edite server/.env com LIVEKIT_URL, LIVEKIT_API_KEY e LIVEKIT_API_SECRET
npm install
npm start
```

Teste o health check:

```bash
curl http://localhost:3001/api/health
```

---

## 4. Deploy em produção (próximo ao Brasil)

### Opção recomendada: Fly.io (`gru` — São Paulo)

O arquivo `server/fly.toml` já está pré-configurado com `primary_region = "gru"` (São Paulo, Brasil):

```bash
cd server
fly launch --no-deploy
fly secrets set \
  LIVEKIT_URL="wss://seu-projeto.livekit.cloud" \
  LIVEKIT_API_KEY="APIxxxxxxxxxxxx" \
  LIVEKIT_API_SECRET="xxxxxxxxxxxxxxxxxxxx" \
  ALLOWED_ORIGINS="https://app.roxyroom,https://mariocesarflore.github.io,https://discord.com"
fly deploy
```

Você também pode hospedar `server/` no **Render**, **Railway** ou qualquer servidor Docker usando `server/Dockerfile`.

---

## 5. Apontar os clientes para o seu backend

Os clientes usam apenas a **URL pública** do backend de tokens (ex.: `https://roxy-room-token-server.fly.dev`):

- **App Desktop (`web/livekit-config.js`)**:
  - Edite `defaultBackend` em `web/livekit-config.js`, OU
  - Defina no DevTools/localStorage: `localStorage.setItem('roxy-livekit-backend', 'https://seu-backend.fly.dev')`, OU
  - Abra com `?backend=https://seu-backend.fly.dev`.
- **Player Web (`web/player.html`)**:
  - Mesma configuração via `web/livekit-config.js`, `localStorage` ou query string `?room=SALA-6863&backend=https://seu-backend.fly.dev`.
- **Plugin Vencord (`vencord-plugin/roxyRoomScreen/RoxyEngine.ts`)**:
  - `localStorage.setItem('roxy-livekit-backend', 'https://seu-backend.fly.dev')` ou `engine.setPreferences({ tokenServerUrl: 'https://seu-backend.fly.dev' })`.

---

## 6. Segurança e permissões de sala

No `server/.env`:

- `ROOM_ACCESS_SECRET`: opcional; se definido, impede entrada em salas sem a chave correta.
- `PUBLISH_ACCESS_SECRET`: opcional; se definido, somente requisições com `publishKey` válido recebem `canPublish: true`.
- `ALLOWED_ORIGINS`: restringe origens CORS permitidas.
- `ADMIN_API_KEY`: habilita endpoints administrativos (`GET /api/rooms/:room/participants`, `DELETE /api/rooms/:room`).
- O player web (`web/app.js`) sempre solicita `role: "viewer"`, recebendo `canPublish: false`.

---

## 7. Roteiro de testes e benchmark (Antes vs. Depois)

Após subir o backend com suas credenciais LiveKit Cloud, valide:

1. Transmissão com 1 espectador (vídeo + áudio do sistema).
2. Transmissão com 3+ espectadores simultâneos (verifique que o **upload** e a **CPU** do transmissor permanecem constantes — apenas 1 stream enviado).
3. Entrada de novo espectador durante uma transmissão em andamento.
4. Saída de espectadores (e pausa via botão `✕ Sair` / retorno via lista de transmissões).
5. Reconexão automática após desligar/religar a rede.
6. Sincronização de áudio e vídeo e ausência de eco (WASAPI exclusion).
7. Fluidez em **60 FPS** (verifique no Modo Dev).
8. Controles do player (play/pause, volume, mute, tela cheia, snapshot, popout).
9. Comparação de **CPU %**, **RAM (MB)** e **Upload (Mbps)** no Gerenciador de Tarefas entre a versão P2P antiga e a nova SFU LiveKit com 1, 3 e 5 espectadores.
