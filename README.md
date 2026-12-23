# ReallyOpenCode CLI

Fork de [OpenCode](https://github.com/anomalyco/opencode) (MIT) centrado exclusivamente en el **CLI/TUI nativo en Rust**. No incluye la app de escritorio, la TUI TypeScript original, servicios web, SDKs ni el resto de paquetes del monorepo.

> No está afiliado ni respaldado por el equipo de OpenCode.

## Qué hay en este repositorio

| Ruta | Contenido |
| --- | --- |
| `packages/cli-rs` | Cliente CLI/TUI nativo en Rust (`opencode-native`): TUI, `mini`, `run`, `session`, `models`, `api`, `acp`, `serve`, `server`, `sync`, `worker`, `/loop`, `/providers`, `/servers`. |
| `packages/server-rs` | Servidor nativo en Rust (`opencode-server`): API HTTP `/api/*`, SSE, runner de sesiones, tools, permisos, MCP, skills, comandos, pairing y workers. |
| `packages/ai-rs` | Librería Rust `opencode-ai` usada por el servidor nativo para hablar con proveedores. |
| `dist/` | Binarios release para Windows y Linux y documentación de distribución. |

Los binarios liberados viven en:

| Plataforma | Cliente | Servidor |
| --- | --- | --- |
| Windows x64 | `dist/windows-x64/opencode.exe` | `dist/windows-x64/opencode-server.exe` |
| Linux x64 (glibc) | `dist/linux-x64/opencode` | `dist/linux-x64/opencode-server` |

Los detalles de distribución están en [`dist/windows-x64/README-WINDOWS.md`](dist/windows-x64/README-WINDOWS.md) y [`dist/linux-x64/README-LINUX.md`](dist/linux-x64/README-LINUX.md).

## Inicio rápido

### Windows

```powershell
cd dist\windows-x64
.\opencode.exe
.\opencode.exe C:\ruta\proyecto
.\opencode.exe --standalone --prompt "Hola" --print-logs
.\opencode-server.exe --help
```

### Linux

```sh
cd dist/linux-x64
chmod +x opencode opencode-server
./opencode
./opencode /ruta/proyecto
./opencode --standalone --prompt "Hola" --print-logs
./opencode-server --help
```

En ambos sistemas el cliente busca el servidor en este orden:

1. `OPENCODE_SERVER_BIN`.
2. `opencode-server` / `opencode-server.exe` junto al cliente.
3. `opencode-server` en `PATH`.
4. Si no existe ninguno, intenta el servidor TypeScript instalado aparte (`OPENCODE_TS_BIN`, o el `opencode` del sistema). El repo no incluye ese servidor TypeScript.

`opencode serve ...` y `opencode acp` también usan el servidor nativo.

## Almacenamiento temporal en RAM (`--ephemeral`)

El servidor nativo guarda su estado en SQLite. Por defecto usa una base aislada en:

```text
~/.local/share/opencode/native/opencode.db
```

Esa base nunca abre ni escribe `~/.local/share/opencode/opencode.db`, el archivo del OpenCode TypeScript real, e ignora `OPENCODE_DB`.

Para trabajo temporal que no debe tocar el disco:

```sh
opencode-server --ephemeral
opencode --ephemeral
OPENCODE_NATIVE_EPHEMERAL=1 opencode --standalone
```

Con `--ephemeral`, `opencode.exe --ephemeral` (Windows) o `opencode --ephemeral` (Linux):

- el servidor privado usa SQLite `:memory:` con `temp_store=MEMORY`;
- no se crea archivo de base de datos, WAL ni temporales de disco;
- sesiones, mensajes, eventos, jobs y claims viven solo en RAM;
- al cerrar el proceso (o al salir de la TUI) todo desaparece.

`--ephemeral` requiere el servidor nativo, no se combina con `--server` ni con `--service` (el servicio compartido persistente no es efímero). Los archivos del proyecto que editen las tools siguen siendo los archivos reales del proyecto; lo efímero es el estado de la aplicación.

## Características principales

### TUI y sesiones nativas

- TUI completa en Rust sobre OpenTUI: historial, streaming, herramientas, diffs, explorador de archivos, imágenes/video, portapapeles, terminales embebidas y subagentes.
- `build` y `plan` integrados; `general` y subagentes mediante `subagent`/`task`.
- Permisos interactivos, auto-aprobación (`--auto`), formularios, preguntas y background jobs.
- El plugin de uso (`opencode-tui-usage`) está integrado de forma nativa: caché, árbol de subagentes, contexto, herramientas, skills, velocidad y modelo, sin Bun ni plugins TypeScript externos.
- Los plugins script (`plugin.toml` + `init.js`) siguen activos. Los plugins TUI TypeScript requieren compilar con `--features ts` y no forman parte del build release.

### Agentes y herramientas

- Tools locales: `read`, `write`, `edit`, `patch`, `grep`, `glob`, `list`, `bash`, `webfetch`, `websearch`, `todowrite`, `subagent`, `task` y `context`.
- **`context`**: el agente puede consultar su propio contexto de invocación: sesión, agente, directorio, modelo y límites, tokens estimados y porcentaje de ventana, herramientas disponibles y dónde se ejecuta cada tool (servidor o worker de PC). Acepta `include` opcional con `session`, `model`, `context`, `tools`, `execution`. Siempre la responde el servidor que corre al agente, aunque el directorio esté enrutado a un worker.
- **Subagentes a escala**: `subagent`/`task` crea tareas `tokio` dentro del proceso del servidor; no hay un proceso ni un hilo del sistema por subagente. Con 500 subagentes no se lanzan miles de procesos transitorios: solo `bash`/comandos/MCP stdio crean procesos cuando la tarea realmente los usa.
- Los watchers de jobs usan un único despachador por eventos de fin de ejecución (no una tarea con polling SQLite cada 25 ms por job), con tick de seguridad de 1 s. Las búsquedas de jobs están indexadas y los descendientes se resuelven con una CTE recursiva.
- Las instantáneas parciales de streaming se espacian automáticamente cuando hay muchos runs concurrentes; el estado final de cada paso siempre se persiste.
- Ejecución híbrida: `opencode worker --server <perfil> --root <carpeta-local> --remote-root <carpeta-remota>` conecta por long-poll a un `opencode-server` y ejecuta `read/write/edit/list/grep/glob/bash` en la PC con mapeo y confinamiento de rutas. El runner enruta las tools al worker cuyo root coincide.

### `/loop` nativo

Motor de cliente persistente por sesión/servidor; el agente no puede modificarlo y no depende de plugins del servidor:

```text
/loop <prompt>                    cada turno
/loop every 2 turns <prompt>      cada N turnos
/loop 5m <prompt>                 por tiempo
/loop once <prompt>               una sola vez
/loop --max 10 <prompt>           tope de iteraciones
/loop status | pause | resume | stop | clear | run
```

Corre solo mientras la TUI nativa está abierta y se reconcilia al reabrir/reconectar.

### Servidores remotos, VPS y pairing

- `opencode server add|list|use|remove|status|pair|disconnect` y perfiles guardados.
- Perfiles SSH con túnel local automático (`ssh -N -L`) o URL directa con contraseña/token.
- `/servers` en la TUI para añadir por SSH/URL/pairing, editar, borrar, probar, desconectar túnel y cambiar de servidor.
- `opencode sync config --server <perfil> --push|--pull [--dry-run] [--force]` con detección de conflictos y backups.
- Pairing nativo en `opencode-server`: `POST /api/pair` y `GET /auth/connect/{code}`, tokens de sesión HMAC-SHA256 compatibles con el servidor TypeScript.
- `/servers` cambia de servidor relanzando la TUI con el perfil elegido; sigue siendo un cliente por proceso.

### Proveedores, credenciales y MCP

- `/providers` y `/connect`: alta/edición/borrado de proveedores OpenAI-compatible, OpenRouter, Ollama, LM Studio, vLLM y LiteLLM; credenciales gestionadas por el servidor.
- `GET /api/config` real y `PATCH /api/experimental/config` preservando JSONC; importación de `auth.json` legacy.
- Servidores MCP externos locales (stdio) y remotos (HTTP/SSE) con reconexión, timeouts y tools registradas.
- Modelos free de OpenCode: sin credencial propia se expone solo el catálogo de coste 0 (sujeto a la cuota del proveedor).

## Rutas y configuración

Usa el layout XDG real de OpenCode, también en Windows:

| Qué | Ruta |
| --- | --- |
| Config | `%OPENCODE_CONFIG_DIR%`, si no `%XDG_CONFIG_HOME%\opencode`, si no `~\.config\opencode` (`opencode.jsonc`, `cli.json`, `service.json`, `skills`, `command`, `plugins`, …) |
| Datos | `%XDG_DATA_HOME%\opencode`, si no `~\.local\share\opencode` (`auth.json`, `log`, `storage`, `snapshot`, `tool-output`, …) |
| Estado | `%XDG_STATE_HOME%\opencode`, si no `~\.local\state\opencode` (`service.json`, `session.json`, `model.json`, …) |
| Base del servidor nativo | `~\.local\share\opencode\native\opencode.db` (override: `OPENCODE_NATIVE_DB`) |

También lee `OPENCODE_CONFIG_CONTENT` (JSON inline) y `auth.json` como fallback de credenciales.

## Compilar desde el código

Requisitos: Rust (el cliente fija `1.99.1` en `packages/cli-rs/rust-toolchain.toml`), Bun solo para descargar la librería estática de OpenTUI y, en Windows, Visual Studio Build Tools (MSVC). El servidor no necesita OpenTUI.

### Windows x64

```powershell
# Consola con vcvars64.bat cargado
cd packages\cli-rs
bun run script/opentui-native.ts --quiet
cargo build --release --bin opencode-native --no-default-features --features script
cd ..\server-rs
cargo build --release --bin opencode-server

copy ..\cli-rs\target\release\opencode-native.exe ..\..\dist\windows-x64\opencode.exe
copy target\release\opencode-server.exe ..\..\dist\windows-x64\opencode-server.exe
```

### Linux x64 (glibc)

```sh
cd packages/cli-rs
bun run script/opentui-native.ts --quiet
cargo build --release --bin opencode-native --no-default-features --features script
cd ../server-rs
cargo build --release --bin opencode-server

mkdir -p ../../dist/linux-x64
cp ../cli-rs/target/release/opencode-native ../../dist/linux-x64/opencode
cp target/release/opencode-server ../../dist/linux-x64/opencode-server
chmod +x ../../dist/linux-x64/opencode ../../dist/linux-x64/opencode-server
```

`packages/cli-rs/script/opentui-native.ts` descarga la librería estática de OpenTUI para el host. Para compilar cruzado desde Windows a Linux se puede usar el target `x86_64-unknown-linux-gnu` con Zig como compilador/linker (`zig cc -target x86_64-linux-gnu` y `zig ar`) y `OPENTUI_LIB_DIR` apuntando a `.opentui/v0.9.18/x86_64-unknown-linux-gnu` (instalado con `bun run script/opentui-native.ts --target x86_64-unknown-linux-gnu`).

## Notas

- Los chats existentes del OpenCode TypeScript en `~/.local/share/opencode/opencode.db` quedan intactos. El servidor nativo usa su propia base aislada; si hay un servicio TypeScript corriendo, el cliente nativo puede reutilizarlo (o usar `--standalone` para el servidor Rust).
- Para probar el servidor Rust sin detener el servicio TypeScript: `OPENCODE_CHANNEL=reallyopencode ./opencode`; usa otro registro de servicio y la misma base nativa aislada.
- `opencode mini` ofrece la interfaz interactiva mínima; `opencode run` sirve para scripts/CI.
- Licencia MIT. Fork comunitario de OpenCode; conserva su licencia y avisos.
