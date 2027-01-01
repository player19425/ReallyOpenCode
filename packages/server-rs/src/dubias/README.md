# Dubias en ReallyOpenCode (`/dubias`)

Integración del probador de huellas de modelos de [Ikaleio/dubias](https://github.com/Ikaleio/dubias)
con los proveedores y credenciales configurados en OpenCode.

## Qué hace

- Genera retos que piden enteros de 1 a 355 (300 por defecto; también modo oficial aleatorio
  292–332 o un tamaño personalizado 80–355).
- Envía los retos con el protocolo del proveedor o forzando `auto` / `chat` / `responses` /
  `anthropic` / `gemini`.
- Guarda cada respuesta cruda, con estado, intentos, modelo devuelto por el upstream y error.
- Puntúa con el detector oficial (`shared-detector-v2`: LDA + kNN + centroides + ranker
  posicional + rerank de shortlist) y calcula la confianza calibrada cuando hay 3 respuestas
  válidas y la calibración enlaza con el banco.
- Muestra ranking, confianza (probabilidad cerrada dentro del banco de referencia), aviso de
  modelo declarado vs detectado, evidencia (`decision`, `sequence`), respuestas crudas y el
  resultado separado del tokenizer probe opcional.
- Historial persistido en `<data dir>/dubias/history.json` y exportación JSON / CSV.
- Cancelación cooperativa en streaming: conserva lo recibido hasta cancelar.

## Datos de referencia

- Se descargan de las fuentes oficiales (`https://lm.ikale.io/data/` y el mirror npm
  `lmfpd-data`) siguiendo `bundle.json` → chunks zstd → `shared_detector.bin`.
- Se verifica el **SHA-256** del detector descomprimido contra `bundle.json` antes de usarlo.
- Se cachea en `<data dir>/dubias/cache/reference.bin` (o en un directorio temporal si el
  servidor corre en modo efímero); el cache también se valida al leerlo.
- `OPENCODE_DUBIAS_DATA_DIR=/ruta` permite usar un directorio local con
  `unified_bank.json` (o `bundle.json`) y `shared_detector.bin`.
  `OPENCODE_DUBIAS_SOURCES=url1,url2` cambia las fuentes.
- Si no se puede descargar ni leer un cache válido, el run falla con un error explícito
  (`cannot download Dubias reference data ...`). Los retos (`templates.json`) y el banco del
  tokenizer (`tokenizer_bank.json`) van embebidos en el binario; el detector de 13 MB no se
  embebe para no inflar el servidor.
- El núcleo de puntuación y el modelo del tokenizer están portados del SDK Rust `lmfpd`
  (MIT, ver `LICENSE.lmfpd`).

## API HTTP

Todas bajo `/api/experimental/dubias`:

| Método | Ruta | Descripción |
| --- | --- | --- |
| GET | `/catalog` | Proveedores/modelos disponibles con icono, formatos, límites y estado de la referencia |
| POST | `/runs` | Inicia un test asíncrono (`models`, `rounds`, `count`, `challengeSize`, `api`, `strict`, `retries`, `concurrency`, `timeout`, `tokenizerProbe`, `maxProbes`, `effort`, `serviceTier`, `stream`) |
| GET | `/runs` | Historial resumido |
| GET | `/runs/{id}` | Estado, progreso, rondas, análisis, respuestas crudas y tokenizer |
| POST | `/runs/{id}/cancel` | Cancela un test en curso |
| GET | `/runs/{id}/export?format=json\|csv` | Descarga el informe |
| GET | `/reference` | Estado de la referencia |
| POST | `/reference/refresh` | Fuerza descarga/verificación |
| POST | `/analyze` | Puntúa respuestas guardadas offline (`outputs`, `strict`) |

Los modelos se resuelven con `Providers::dubias_target`: usa la misma configuración
(`provider.<id>.options.baseURL`/`apiKey`, `headers`, `api`, `package`), credenciales activas,
`auth.json` y variables de entorno que las sesiones de OpenCode. Para el proveedor `opencode`
sin clave real usa la clave pública `public` y las URLs de inferencia de OpenCode por protocolo.
Las claves nunca se guardan en el run ni aparecen en exports/errores (se redactan).

## TUI

Comando `/dubias` y entrada en la paleta (`ro.dubias`, grupo System). Toda la interfaz son
diálogos `Select`/`Prompt` de OpenTUI, por lo que **cada fila es clicable con el ratón** además
de teclado:

1. Menú principal: Nuevo test, Historial, Referencia (actualizar), aviso.
2. Selector de modelos: una fila por modelo y una fila «Todos los modelos de <proveedor>»;
   clic alterna la selección; «Continuar con N modelos» avanza.
3. Configuración: clic en cada fila abre/alterna rondas, tamaño del reto (300 / oficial
   aleatorio / personalizado), formato API, tokenizer probe, concurrencia, muestras por ronda,
   reintentos, modo estricto; «Iniciar test».
4. Progreso: se refresca cada ~0,8 s; filas por modelo con detalle de cada ronda; botón
   «Cancelar test»; al terminar aparecen «Ver resultados», «Exportar JSON/CSV».
5. Resultados: clic en un modelo muestra ranking (score/confianza), aviso declarado vs
   detectado, rondas; clic en una ronda muestra respuestas crudas, prompts y análisis JSON;
   exportaciones guardan `dubias-<id>.json|csv` en el directorio actual.

## Limitaciones conocidas

- El catálogo de modelos.dev que consume OpenCode no trae imágenes de logo; se muestran
  glifos propios para proveedores/familias conocidos (`provider_icon` / `model_icon`) y nada
  si no hay icono en el catálogo.
- El banco del tokenizer embebido es una foto del `data/tokenizer_bank.json` del repo de
  Dubias; el posterior se recalcula localmente sobre las observaciones guardadas.
- El tamaño de reto distinto de 292–332 es funcional (el scoring acepta cualquier
  `expected_count` ≥ 80), pero el banco de referencia se muestreó con 292–332: para comparar
  con la bibliografía conviene usar el modo oficial o 300.
- La cancelación no interrumpe la descarga inicial de la referencia (solo las peticiones a
  los modelos); el run se marca cancelado al terminar la descarga.
- `created_at` del informe del tokenizer usa milisegundos (no ISO) para ser JSON-friendly.
