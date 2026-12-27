# opencode-rs

CLI nativo en Rust para ejecutar [OpenCode](https://github.com/sst/opencode) en Android/Termux con
proxy fail-closed, rotación de IP, `continue` automático, verificación de IP con un chat de prueba
e inicio automático con el boot de Android.

> **Alcance real:** el motor de OpenCode es un programa grande en TypeScript/Bun. `opencode-rs`
> es un **wrapper/supervisor nativo en Rust** sobre el CLI real de OpenCode que instala
> [OpenTermuxCode](https://github.com/elmendezz/OpenTermuxCode). No reimplementa el agente.
> Todos los subcomandos normales (`run`, `session`, `serve`, `models`, ...) se delegan al binario
> real `opencode`. La capa Rust agrega red, recuperación, prueba de IP y boot.

## Características

- **Binario nativo estático** (solo `std`, sin runtime ni shebang) para Termux `armv7l` y `aarch64`.
- **Entorno de proxy fail-closed**: define `HTTP(S)_PROXY`, `ALL_PROXY` (mayúsculas/minúsculas),
  `NODE_USE_ENV_PROXY=1`, `NO_PROXY` y el orden de cifrado TLS que los modelos gratis necesitan en
  Node `armv7`.
- **`run` supervisado**: fuerza streaming JSON interno, detecta `FreeUsageLimitError` (HTTP 429),
  cortes o timeouts, rota la IP, verifica la nueva IP con un chat de prueba y luego envía
  `continue` a la misma sesión hasta que el stream se reanuda y termina.
- **Chat de prueba de IP**: tras cada rotación se usa un chat dedicado (`responde ok` por defecto,
  sesión persistida) para comprobar que la IP de salida sirve. Si no llega texto, rota otra vez.
  Cuando responde OK, el chat se archiva, la siguiente prueba crea un chat nuevo y el chat
  archivado se programa para borrarse 12 horas después con un worker en segundo plano
  (`opencode-rs cleanup` también borra los vencidos en cada arranque, así un reinicio no los pierde).
- **Control manual de IP**: `opencode-rs ip status` / `opencode-rs ip next`.
- **Boot de Android**: `opencode-rs install-boot` escribe un script en Termux:Boot que inicia el
  pool y el servidor OpenCode (sin depender de `/usr/bin/env`, que falla en Termux:Boot).

## Requisitos

- Termux con [OpenTermuxCode](https://github.com/elmendezz/OpenTermuxCode) instalado
  (`~/.local/share/opentermuxcode/scripts/{pool.sh,warp-start.sh}` y `$PREFIX/bin/opencode`).
- App [Termux:Boot](https://f-droid.org/packages/com.termux.boot/) abierta al menos una vez.

## Instalación

Descarga el binario para tu ABI:

```sh
# armv7l
curl -L -o $PREFIX/bin/opencode-rs \
  https://github.com/elmendezz/opencode-rs/releases/latest/download/opencode-rs-armv7-linux-androideabi
# aarch64
curl -L -o $PREFIX/bin/opencode-rs \
  https://github.com/elmendezz/opencode-rs/releases/latest/download/opencode-rs-aarch64-linux-android
chmod +x $PREFIX/bin/opencode-rs
```

Instala el arranque y, opcionalmente, usa el binario Rust como `opencode`:

```sh
opencode-rs install-boot
mv "$HOME/.local/bin/opencode" "$HOME/.local/bin/opencode-legacy" 2>/dev/null || true
ln -sf "$PREFIX/bin/opencode-rs" "$HOME/.local/bin/opencode"
```

Prueba el arranque sin reiniciar:

```sh
opencode-rs boot
```

## Uso

```text
opencode-rs run [flags de OpenCode run] [mensaje...]
opencode-rs probe [--prompt "responde ok"] [--timeout 180] [--max-switches N]
opencode-rs ip status|next
opencode-rs cleanup [--worker]
opencode-rs boot
opencode-rs install-boot [--no-backup]
opencode-rs help | --rs-help
opencode-rs --rs-version
opencode-rs <cualquier otra cosa>     # se delega al binario real de OpenCode
```

Ejemplos:

```sh
opencode-rs run "explica este repo"
opencode-rs run --session ses_abc123 "continua la tarea"
opencode-rs ip next
opencode-rs probe --prompt "responde ok" --max-switches 4
```

### Cómo funciona la recuperación

1. `opencode-rs run` ejecuta OpenCode en modo `--standalone` con config aislada
   (`$DEST/run/opencode-rs/config/opencode.json = {}`) para que el plugin de reintentos de
   OpenTermuxCode no rote IPs en paralelo.
2. Lee el stream JSONL, imprime solo eventos de texto en modo humano (JSON crudo con
   `--format json`) y guarda el `sessionID`.
3. Ante free-limit (`provider.free-limit` / `FreeUsageLimitError` / 429) mata el proceso, rota con
   `pool.sh next` y prueba la nueva IP con el chat dedicado hasta recibir texto. Cada prueba
   fallida rota de nuevo.
4. Reanuda la sesión original con `continue`, conservando `--model`, `--agent`, `--auto`,
   `--thinking`, `--server`, etc. Si el stream se corta otra vez, envía `continue` de nuevo.
5. Ante un corte normal (timeout, EOF, salida distinta de 0) sin free-limit, envía `continue`
   directo; si ese `continue` choca con free-limit, entonces rota y prueba IP.

### Variables de entorno

| Variable | Valor por defecto | Uso |
|---|---|---|
| `OUC_WARP_DEST` / `OPENCODE_RS_DEST` | `~/.local/share/opentermuxcode` | Directorio de OpenTermuxCode (`scripts/pool.sh`, `logs/`, `run/`) |
| `OUC_WARP_PROXY` / `OPENCODE_RS_PROXY` | `http://127.0.0.1:8789` | Proxy fail-closed |
| `OPENCODE_RS_REAL` / `OTC_REAL_BIN` | autodetectado | Binario real de OpenCode |
| `OPENCODE_RS_PROBE_PROMPT` | `responde ok` | Mensaje de prueba |
| `OPENCODE_RS_PROBE_SESSION` | persistido en `$DEST/run/opencode-rs/probe-session` | Chat dedicado de prueba |
| `OPENCODE_RS_DELETE_HOURS` | `12` | Horas desde que se archiva hasta borrar el chat de prueba |
| `OPENCODE_RS_IDLE_TIMEOUT` | `180` | Segundos sin eventos para considerar corte |
| `OPENCODE_RS_PROBE_TIMEOUT` | `180` | Segundos sin eventos para considerar fallida la prueba |
| `OPENCODE_RS_SWITCH_TIMEOUT` | `260` | Segundos máximos para `pool.sh next` |
| `OPENCODE_RS_MAX_CONTINUES` | `20` (`0` = ilimitado) | Máximo de `continue` automáticos |
| `OPENCODE_RS_MAX_SWITCHES` | `0` (ilimitado) | Máximo de cambios de IP por recuperación |

`run` acepta y elimina antes de llamar a OpenCode: `--probe-session`, `--probe-prompt`,
`--max-continues`.

### Logs y estado

- `$DEST/logs/opencode-rs.log` — actividad del wrapper.
- `$DEST/logs/boot.log` — salida del boot.
- `$DEST/run/opencode-rs/probe-session` — ID del chat de prueba (se borra al archivar uno que respondió OK).
- `$DEST/run/opencode-rs/deletion-queue` — entradas `<due_epoch>\t<session_id>` esperando el borrado a las 12h.
- `$DEST/run/opencode-rs/config/` — config aislada para runs/pruebas supervisados.

## Compilar desde fuente

```sh
cargo build --release
```

Cross-compile con NDK:

```sh
export NDK=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin
CC_armv7_linux_androideabi=$NDK/armv7a-linux-androideabi24-clang \
CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER=$NDK/armv7a-linux-androideabi24-clang \
AR_armv7_linux_androideabi=$NDK/llvm-ar cargo build --release --target armv7-linux-androideabi
```

## Licencia

MIT — ver [LICENSE](LICENSE). OpenCode y OpenTermuxCode son proyectos separados de sus autores.
