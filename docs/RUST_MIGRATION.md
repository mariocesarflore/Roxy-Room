# Migração do Roxy Room para Rust

O backend nativo do **Roxy Room** foi reescrito em **Rust** dentro do workspace [`rust/`](../rust/), mantendo:
- **100% do design visual atual** (a pasta `web/` é servida diretamente no WebView2 via `wry` + `tao`, sem recriar a interface).
- **100% do isolamento real de áudio por aplicativo** (WASAPI **Process Loopback** com `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`, excluindo toda a árvore de processos do Discord ou de qualquer app selecionado).
- **100% da integração com LiveKit Cloud (SFU)** (sem reintroduzir P2P).

---

## Estrutura do Workspace Rust

```text
rust/
├── Cargo.toml
├── build-rust.bat
└── crates/
    ├── roxy-core/           # Biblioteca compartilhada
    │   ├── process.rs       # Árvore de processos Windows e resolução de PID raiz
    │   ├── audio_dsp.rs     # Conversão (PCM 8/16/24/32, f32/f64), downmix estéreo e resampling 48 kHz
    │   ├── audio_capture.rs # WASAPI Process Loopback (EXCLUDE) + enumeração + fallback + MMCSS
    │   ├── ws_server.rs     # Servidor WebSocket assíncrono Tokio (127.0.0.1:8085 / 8095)
    │   └── logging.rs       # Log rotativo em %TEMP%\RoxyRoom_audio.log
    ├── roxy-audio-helper/   # RoxyAudioHelper.exe (plugin Vencord/Discord)
    └── roxy-app/            # RoxyRoom.exe (WebView2 + bandeja + hotkey Alt+G + bridge)
```

---

## Isolamento de Áudio por Aplicativo (Prioridade Máxima)

Implementado em `rust/crates/roxy-core/src/audio_capture.rs` e `process.rs`:

- Lista aplicativos com sessões de áudio ativas (`IMMDeviceEnumerator` → `IAudioSessionManager2`), ignorando sons do sistema e deduplicando por executável.
- Sempre exibe o Discord (`Discord.exe`, `DiscordCanary.exe`, `DiscordPTB.exe`) se estiver em execução.
- Resolve o **PID raiz** da árvore de processos (`CreateToolhelp32Snapshot`, com proteção contra ciclos).
- Ativa captura nativa **WASAPI Process Loopback** (`ActivateAudioInterfaceAsync` com `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` e `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`), exigindo Windows 10 2004 (build 19041) ou superior.
- Caso o sistema não suporte Process Loopback, faz fallback automático para loopback padrão e envia `audioStatus: "fallback"` para a interface.
- Recupera automaticamente em caso de troca/remoção do dispositivo de saída (`AUDCLNT_E_DEVICE_INVALIDATED`).
- Mantém prioridade de tempo real via **MMCSS (`Audio`)**.
- O helper `RoxyAudioHelper.exe` mantém um guardião do PID raiz do Discord: se o Discord reiniciar durante a transmissão, a exclusão é reativada automaticamente sem vazar eco.

---

## Como compilar no Windows

1. Instale o **Rust** via [https://rustup.rs/](https://rustup.rs/) (toolchain MSVC `stable-x86_64-pc-windows-msvc`).
2. Certifique-se de ter o **Visual Studio Build Tools** com **Desenvolvimento para desktop com C++**.
3. Execute:
   ```powershell
   cd rust
   .\build-rust.bat
   ```
   Isso gera:
   - `bin-rust\RoxyRoom.exe`
   - `bin-rust\RoxyAudioHelper.exe` (também copiado para `%LOCALAPPDATA%\RoxyRoom\RoxyAudioHelper.exe`)
   - `bin-rust\web\` (interface idêntica + LiveKit SFU)

4. Para rodar os testes unitários do DSP e do parser de bridge:
   ```powershell
   cd rust
   cargo test --workspace
   ```

---

## Observações técnicas

- Os arquivos C++ legados em `src/` foram **mantidos temporariamente** para comparação de desempenho (CPU/RAM) lado a lado antes de remover o build antigo.
- Recursos secundários que ainda estão apenas no shell C++ (`DiscordManager` IPC OAuth/RPC completo e janela `NativePlayerWindow` D3D11 separada) podem ser portados incrementalmente para `roxy-app` sem afetar a captura de áudio isolada nem a transmissão LiveKit SFU.
