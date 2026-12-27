'use strict';

// ─── DOM Elements ─────────────────────────────────────────────────────────────
const videoEl = document.getElementById('streamVideo');
const statusBadge = document.getElementById('statusBadge');
const roomTag = document.getElementById('roomTag');
const hubOverlay = document.getElementById('hubOverlay');
const roomInput = document.getElementById('roomInput');
const btnConnect = document.getElementById('btnConnect');
const audioToggleBtn = document.getElementById('audioToggleBtn');
const volumeSlider = document.getElementById('volumeSlider');
const fullscreenBtn = document.getElementById('fullscreenBtn');
const changeRoomBtn = document.getElementById('changeRoomBtn');
const leaveRoomBtn = document.getElementById('leaveRoomBtn');
const leaveHeaderBtn = document.getElementById('leaveHeaderBtn');
const unmuteOverlay = document.getElementById('unmuteOverlay');
const viewportArea = document.getElementById('viewportArea');

// ─── State (LiveKit Cloud SFU) ────────────────────────────────────────────────
let lkRoom = null;
let currentRoom = '';
let myIdentity = null;
let activeStreamerIdentity = null;
let activeVideoTrack = null;
let activeAudioTrack = null;

// ─── Safe Storage Helpers (Handles Discord iframe sandbox security restrictions) ─
function safeGetStorage(key) {
  try { return localStorage.getItem(key); } catch (e) { return null; }
}
function safeSetStorage(key, val) {
  try { localStorage.setItem(key, val); } catch (e) {}
}
function safeRemoveStorage(key) {
  try { localStorage.removeItem(key); } catch (e) {}
}

function sanitizeRoom(raw) {
  return (raw || '').trim().toUpperCase().replace(/[^A-Z0-9_-]/g, '');
}

function getInitialRoom() {
  try {
    const urlParams = new URLSearchParams(window.location.search);
    const qRoom = urlParams.get('room') || urlParams.get('sala');
    if (qRoom) return sanitizeRoom(qRoom);

    const hash = window.location.hash.replace('#', '');
    if (hash && (hash.startsWith('SALA-') || hash.startsWith('DC-') || hash.startsWith('ROXY-') || hash.startsWith('MDP-') || hash.length <= 36)) {
      return sanitizeRoom(hash);
    }
  } catch (e) {}

  return sanitizeRoom(safeGetStorage('roxy-player-last-room') || safeGetStorage('mdp-player-last-room') || '');
}

function attachMediaToPlayer() {
  const tracks = [];
  if (activeVideoTrack?.mediaStreamTrack) tracks.push(activeVideoTrack.mediaStreamTrack);
  if (activeAudioTrack?.mediaStreamTrack) tracks.push(activeAudioTrack.mediaStreamTrack);

  if (!tracks.length) {
    if (videoEl) videoEl.srcObject = null;
    if (unmuteOverlay) unmuteOverlay.style.display = 'none';
    if (statusBadge && currentRoom) {
      statusBadge.textContent = '🟢 Conectado (Aguardando Vídeo)';
      statusBadge.className = 'status-badge connected';
    }
    return;
  }

  const remoteStream = new MediaStream(tracks);
  if (!videoEl) return;

  videoEl.srcObject = remoteStream;
  if ('playoutDelayHint' in videoEl) videoEl.playoutDelayHint = 0;
  videoEl.setAttribute('playsinline', '');
  videoEl.setAttribute('webkit-playsinline', '');
  videoEl.volume = parseFloat(volumeSlider ? volumeSlider.value : 1) || 1;

  // Inicia mutado para garantir autoplay em qualquer navegador/iframe
  videoEl.muted = true;
  videoEl.play().then(() => {
    if (statusBadge) {
      statusBadge.textContent = '🟢 Transmitindo Ao Vivo';
      statusBadge.className = 'status-badge connected';
    }
    videoEl.muted = false;
    const unmuteTest = videoEl.play();
    if (unmuteTest !== undefined) {
      unmuteTest.then(() => {
        if (audioToggleBtn) {
          audioToggleBtn.textContent = '🔊 Áudio Ativo';
          audioToggleBtn.classList.add('active');
        }
        if (unmuteOverlay) unmuteOverlay.style.display = 'none';
      }).catch(() => {
        videoEl.muted = true;
        videoEl.play().catch(() => {});
        if (audioToggleBtn) {
          audioToggleBtn.textContent = '🔇 Clicar p/ Áudio';
          audioToggleBtn.classList.remove('active');
        }
        if (unmuteOverlay) unmuteOverlay.style.display = 'flex';
      });
    }
  }).catch((err) => {
    console.error('[LiveKit] Erro ao reproduzir vídeo:', err);
  });
}

// ─── Connect to Room (LiveKit Cloud SFU - Viewer Only) ───────────────────────
async function connectToRoom(room) {
  const clean = sanitizeRoom(room);
  if (!clean) {
    showHub();
    return;
  }

  currentRoom = clean;
  safeSetStorage('roxy-player-last-room', clean);
  if (roomInput) roomInput.value = clean;
  if (roomTag) {
    roomTag.textContent = 'SALA: ' + clean;
    roomTag.style.display = 'inline-flex';
  }
  if (leaveHeaderBtn) leaveHeaderBtn.style.display = 'inline-flex';
  if (leaveRoomBtn) leaveRoomBtn.style.display = 'inline-flex';
  if (statusBadge) {
    statusBadge.textContent = 'Conectando ao Servidor...';
    statusBadge.className = 'status-badge';
  }
  if (hubOverlay) hubOverlay.style.display = 'none';

  await cleanupConnection();

  try {
    const lkSDK = await window.RoxyLiveKit.ensureSDK();
    myIdentity = window.RoxyLiveKit.generateIdentity('viewer');

    const tokenData = await window.RoxyLiveKit.fetchToken({
      room: clean,
      identity: myIdentity,
      name: 'Espectador Web',
      role: 'viewer',
      metadata: { client: 'web-player', role: 'viewer' },
    });

    const lk = new lkSDK.Room(window.RoxyLiveKit.createRoomOptions());
    lkRoom = lk;
    const RoomEvent = lkSDK.RoomEvent;

    lk.on(RoomEvent.TrackSubscribed, (track, _publication, participant) => {
      try {
        if (track.receiver) window.RoxyLiveKit.applyLowLatencyReceiver(track.receiver);
        window.RoxyLiveKit.applyLowLatencyToRoom(lk);
      } catch (e) {}

      if (track.kind === 'video') {
        activeStreamerIdentity = participant.identity;
        activeVideoTrack = track;
        attachMediaToPlayer();
      } else if (track.kind === 'audio') {
        if (!activeStreamerIdentity || activeStreamerIdentity === participant.identity) {
          activeStreamerIdentity = participant.identity;
          activeAudioTrack = track;
          attachMediaToPlayer();
        }
      }
    });

    lk.on(RoomEvent.TrackUnsubscribed, (track, _publication, participant) => {
      if (participant.identity !== activeStreamerIdentity) return;
      if (track.kind === 'video') {
        activeVideoTrack = null;
        if (!activeAudioTrack) activeStreamerIdentity = null;
        attachMediaToPlayer();
      } else if (track.kind === 'audio') {
        activeAudioTrack = null;
        attachMediaToPlayer();
      }
    });

    lk.on(RoomEvent.ParticipantDisconnected, (participant) => {
      if (participant.identity === activeStreamerIdentity) {
        activeStreamerIdentity = null;
        activeVideoTrack = null;
        activeAudioTrack = null;
        if (videoEl) videoEl.srcObject = null;
        if (unmuteOverlay) unmuteOverlay.style.display = 'none';
        if (statusBadge) {
          statusBadge.textContent = 'Transmissão Encerrada';
          statusBadge.className = 'status-badge';
        }
      }
    });

    lk.on(RoomEvent.Reconnecting, () => {
      if (statusBadge) {
        statusBadge.textContent = 'Reconectando...';
        statusBadge.className = 'status-badge';
      }
    });

    lk.on(RoomEvent.Reconnected, () => {
      window.RoxyLiveKit.applyLowLatencyToRoom(lk);
      if (statusBadge) {
        statusBadge.textContent = activeVideoTrack ? '🟢 Transmitindo Ao Vivo' : '🟢 Conectado (Aguardando Vídeo)';
        statusBadge.className = 'status-badge connected';
      }
    });

    lk.on(RoomEvent.Disconnected, () => {
      if (lkRoom !== lk) return;
      if (statusBadge) {
        statusBadge.textContent = 'Desconectado';
        statusBadge.className = 'status-badge';
      }
    });

    await lk.connect(tokenData.url, tokenData.token, { autoSubscribe: true });
    window.RoxyLiveKit.applyLowLatencyToRoom(lk);

    if (statusBadge && !activeVideoTrack) {
      statusBadge.textContent = '🟢 Conectado (Aguardando Vídeo)';
      statusBadge.className = 'status-badge connected';
    }
  } catch (err) {
    console.error('[LiveKit] Erro ao conectar na sala:', err);
    if (statusBadge) {
      statusBadge.textContent = 'Erro ao conectar';
      statusBadge.className = 'status-badge';
    }
  }
}

async function cleanupConnection() {
  activeStreamerIdentity = null;
  activeVideoTrack = null;
  activeAudioTrack = null;
  if (lkRoom) {
    const oldRoom = lkRoom;
    lkRoom = null;
    try { await oldRoom.disconnect(); } catch (e) {}
  }
}

async function showHub() {
  await cleanupConnection();
  currentRoom = '';
  safeRemoveStorage('roxy-player-last-room');
  safeRemoveStorage('mdp-player-last-room');
  if (videoEl) videoEl.srcObject = null;
  if (unmuteOverlay) unmuteOverlay.style.display = 'none';
  if (hubOverlay) hubOverlay.style.display = 'flex';
  if (roomTag) roomTag.style.display = 'none';
  if (leaveHeaderBtn) leaveHeaderBtn.style.display = 'none';
  if (leaveRoomBtn) leaveRoomBtn.style.display = 'none';
  if (statusBadge) {
    statusBadge.textContent = 'Aguardando Sala';
    statusBadge.className = 'status-badge';
  }
  try {
    const url = new URL(window.location);
    url.searchParams.delete('room');
    window.history.replaceState({}, '', url.pathname);
  } catch (e) {}
  if (roomInput) {
    roomInput.value = '';
    roomInput.focus();
  }
}

// ─── Button Actions & Event Handlers ──────────────────────────────────────────
if (btnConnect) {
  btnConnect.addEventListener('click', () => {
    const val = roomInput ? roomInput.value.trim() : '';
    if (val) connectToRoom(val);
  });
}

if (roomInput) {
  roomInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      const val = roomInput.value.trim();
      if (val) connectToRoom(val);
    }
  });
}

if (leaveRoomBtn) leaveRoomBtn.addEventListener('click', showHub);
if (leaveHeaderBtn) leaveHeaderBtn.addEventListener('click', showHub);
if (changeRoomBtn) changeRoomBtn.addEventListener('click', showHub);

function unmuteAudio() {
  if (videoEl && videoEl.srcObject) {
    videoEl.muted = false;
    videoEl.volume = parseFloat(volumeSlider ? volumeSlider.value : 1) || 1;
    videoEl.play().catch(() => {});
    if (audioToggleBtn) {
      audioToggleBtn.textContent = '🔊 Áudio Ativo';
      audioToggleBtn.classList.add('active');
    }
    if (unmuteOverlay) unmuteOverlay.style.display = 'none';
    if (statusBadge && statusBadge.textContent.includes('Toque')) {
      statusBadge.textContent = '🟢 Transmitindo Ao Vivo';
    }
  }
}

if (unmuteOverlay) unmuteOverlay.addEventListener('click', unmuteAudio);
if (viewportArea) {
  viewportArea.addEventListener('click', (e) => {
    if (videoEl && videoEl.muted && videoEl.srcObject && e.target !== leaveRoomBtn && e.target !== changeRoomBtn) {
      unmuteAudio();
    }
  });
}

if (audioToggleBtn) {
  audioToggleBtn.addEventListener('click', () => {
    if (!videoEl) return;
    videoEl.muted = !videoEl.muted;
    if (!videoEl.muted) {
      videoEl.volume = parseFloat(volumeSlider ? volumeSlider.value : 1) || 1;
      audioToggleBtn.textContent = '🔊 Áudio Ativo';
      audioToggleBtn.classList.add('active');
      if (unmuteOverlay) unmuteOverlay.style.display = 'none';
    } else {
      audioToggleBtn.textContent = '🔇 Áudio Mutado';
      audioToggleBtn.classList.remove('active');
    }
  });
}

if (volumeSlider) {
  volumeSlider.addEventListener('input', () => {
    if (!videoEl) return;
    videoEl.volume = parseFloat(volumeSlider.value);
    if (videoEl.muted && volumeSlider.value > 0) {
      videoEl.muted = false;
      if (audioToggleBtn) {
        audioToggleBtn.textContent = '🔊 Áudio Ativo';
        audioToggleBtn.classList.add('active');
      }
      if (unmuteOverlay) unmuteOverlay.style.display = 'none';
    }
  });
}

if (fullscreenBtn) {
  fullscreenBtn.addEventListener('click', () => {
    if (!document.fullscreenElement) {
      document.documentElement.requestFullscreen().catch(() => {});
    } else {
      document.exitFullscreen().catch(() => {});
    }
  });
}

// Wheel zoom
let scale = 1, offsetX = 0, offsetY = 0;
if (videoEl) {
  videoEl.addEventListener('wheel', (e) => {
    e.preventDefault();
    scale = Math.min(5, Math.max(1, scale + (e.deltaY < 0 ? 0.2 : -0.2)));
    if (scale <= 1) { offsetX = 0; offsetY = 0; }
    videoEl.style.transform = `scale(${scale}) translate(${offsetX / scale}px, ${offsetY / scale}px)`;
  }, { passive: false });
}

window.addEventListener('beforeunload', () => {
  if (lkRoom) {
    try { lkRoom.disconnect(); } catch (e) {}
    lkRoom = null;
  }
});

// ─── Initialize ───────────────────────────────────────────────────────────────
const initial = getInitialRoom();
if (initial) {
  connectToRoom(initial);
} else {
  showHub();
}
