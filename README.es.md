[English](README.md) | [한국어](README.ko.md) | [中文](README.zh.md) | [日本語](README.ja.md) | Español

# bungee (번지)

<p align="center">
  <img src="assets/bungee-hero.png" alt="bungee" width="320">
</p>

> **Habla con Claude Code y deja que la app oficial Skydive haga el trabajo en tu Mac.**

bungee (번지, se pronuncia más o menos "bon-yi") es la cuerda de seguridad entre Claude Code y la app oficial Skydive. Pides algo como "abre la Calculadora y calcula 42 * 17", y Claude ordena el objetivo, el alcance, los límites y la prueba de que terminó en una sola instrucción clara. Después se la entrega, a través de la CLI de bungee, a la app Skydive que ya está abierta. Claude no maneja tu pantalla por su cuenta ni busca otro camino si algo falla.

[Inicio rápido](#inicio-rápido) • [Ejemplos del día a día](#ejemplos-del-día-a-día) • [Cómo funciona](#cómo-funciona) • [Conviene saber](#conviene-saber) • [Requisitos](#requisitos) • [Avanzado: modo directo (experimental)](#avanzado-modo-directo-experimental)

---

## Inicio rápido

### 1. Añade el marketplace

```
/plugin marketplace add https://github.com/fivetaku/gptaku_plugins.git
```

### 2. Instala

```
/plugin install bungee@gptaku-plugins
```

### 3. Reinicia Claude Code

(Los comandos nuevos solo se registran tras reiniciar.)

### 4. Comprueba que todo está listo

```
/bungee app status
```

Solo informa de si Skydive puede recibir una tarea. No envía nada.

### 5. Delega

```
/bungee abre la Calculadora, calcula 42 * 17 y deja el resultado a la vista
```

---

## Ejemplos del día a día

- "Abre la Calculadora, calcula 42 * 17 y deja el resultado a la vista."
- "Haz una presentación de un viaje de 3 días a Busan y guárdala en Descargas como Busan-3days.pptx."
- "Ordena las notas de la reunión que tengo en el escritorio y resume en una diapositiva lo que queda pendiente."

Si solo preguntas cómo funciona o pides un borrador de la instrucción, Claude responde o redacta, pero no envía nada. Solo envía cuando le pides claramente que lo ejecute.

---

## Cómo funciona

```
"Encárgale esto a Skydive"
  → Ordena la instrucción: objetivo, alcance y límites, pautas, prueba de finalización (nombre de archivo, contenido, número de diapositivas…)
  → Comprueba con app status: si Skydive está listo y si hay un borrador en el cuadro de entrada
  → (Si crea un archivo) revisa dónde se guardará con app status --save-to
  → Envía una sola vez con app send --stdin --json
  → Sigue el avance con app status --task-id
  → Verifica el resultado por separado
```

- Antes de enviar se ejecuta `bin/bungee app status --json`. Si no está listo, o si ya hay un borrador en el cuadro de entrada, se detiene. No sobrescribe borradores ni envía automáticamente uno existente, aunque el texto sea idéntico.
- La instrucción es una sola línea en UTF-8 (máximo 4096 bytes) y se pasa por la entrada estándar:

  ```bash
  printf '%s\n' 'Abre la Calculadora, calcula 42 * 17 y deja el resultado a la vista.' | bin/bungee app send --stdin --json
  ```

- Si la tarea crea un archivo, primero se confirma el destino. El Escritorio puede sincronizarse con iCloud, así que conviene elegir una ruta que en `save_target` figure como local y con `available: true`. Esta comprobación no detecta todos los servicios de sincronización de terceros.

  ```bash
  bin/bungee app status --save-to "$HOME/Downloads/Busan-3days.pptx" --json
  ```

- `submitted` y `task_id` solo significan que la tarea fue recibida, no que haya terminado. Para ver el avance:

  ```bash
  bin/bungee app status --task-id 17 --json
  ```

  El 17 es solo un ejemplo: usa el `task_id` que te devuelva.
- `done` significa que la tarea terminó, no que haya salido bien. El nombre del archivo, el contenido o el número de diapositivas se comprueban aparte.
- Con `busy`, `blocked`, `unknown` o `unconfirmed` (recepción incierta) no se reenvía automáticamente.

---

## Conviene saber

**Hace falta la app oficial Skydive.** bungee solo conecta Claude Code con esa app y no la abre por ti. Comprueba que el Mac esté desbloqueado, que haya una única instancia de la app oficial en ejecución y que hayas iniciado sesión.

**Los permisos son de dos lados.** La app desde la que ejecutas la CLI (Terminal o tu IDE) necesita el permiso de Accesibilidad; sigue las indicaciones de Claude para activarlo. Los permisos que necesita la propia Skydive se conceden aparte, dentro de esa app. En el modo de delegación no se usa el permiso de Grabación de pantalla de bungee.

**Consume tu cupo de uso y toca el contenido de tu pantalla.** Lo que delegas cuenta para tu cupo en Skydive. Además, Skydive ve y manipula lo que hay en pantalla mientras trabaja, así que cierra antes las ventanas que no quieras que vea, sobre todo las que muestren datos personales.

**El resultado se verifica aparte.** bungee solo puede decirte "recibido" y "terminado". Si el resultado es correcto lo comprobáis tú o Claude con la prueba de finalización acordada.

**No reenvíes.** Si no se puede confirmar la recepción, mira el estado en la propia app Skydive en lugar de enviar de nuevo.

---

## Requisitos

- [Claude Code](https://docs.anthropic.com/claude-code) CLI
- macOS (Apple Silicon o Intel). Los binarios para ambas arquitecturas forman parte de los objetivos de publicación, pero aún no se han verificado en todos los equipos.
- La app oficial Skydive, con sesión iniciada y sus permisos concedidos
- En el primer uso, la CLI descarga el binario de la versión correspondiente desde GitHub Releases, comprueba su SHA256 y lo guarda en `~/.bungee/bin`. Si no quieres descargas automáticas, define `BUNGEE_NO_DOWNLOAD=1` y apunta `BUNGEE_BIN` a un binario compilado por ti.
- Para compilar la versión de desarrollo desde el código fuente hacen falta Rust, Swift y Xcode:

  ```bash
  cargo build --manifest-path rust/Cargo.toml --release
  ```

---

## Avanzado: modo directo (experimental)

Además de delegar en Skydive, bungee incluye una vía directa independiente: comprobar la conexión sin tocar nada (`run`, `observe`, `doctor`, `auth`, `probe`) y, solo si lo pides de forma explícita, manejar el ratón y el teclado. No pasa por la app oficial, es una función avanzada y experimental, y conviene leer antes [DISCLAIMER.md](DISCLAIMER.md).

- Por defecto solo observa y no envía ninguna entrada al sistema. Solo hace clics y escribe de verdad si añades `--live-input`.
- Requiere el permiso de Grabación de pantalla y, para clics o escritura reales, también el de Accesibilidad. Conceder permisos no equivale a autorizar acciones.
- Usa la sesión OAuth local de Codex y comparte su cupo de uso. Limita siempre `--timeout`.
- Si tocas el ratón o el teclado durante la acción, o pulsas Esc dos veces, se detiene al instante y no reintenta por su cuenta.

Para el uso diario recomendamos la delegación en Skydive descrita arriba.

---

## Licencia

MIT. Consulta [LICENSE](LICENSE) y [DISCLAIMER.md](DISCLAIMER.md). bungee es una herramienta independiente y no oficial, sin relación con quienes desarrollan Skydive.

---

<div align="center">

**Dilo en una frase. bungee se encarga del resto.**

</div>
