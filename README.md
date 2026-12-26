<p align="center">
  <img src="docs/images/banner.svg" alt="UEMon — Monitor nativo em Rust para compilações do Unreal Engine no Windows" width="100%" />
</p>

<p align="center">
  <a href="#funcionalidades">✨ Funcionalidades</a> ·
  <a href="#comecar">🚀 Começar</a> ·
  <a href="#como-funciona">🧠 Como funciona</a> ·
  <a href="#configuracao">⚙️ Configuração</a> ·
  <a href="#estrutura">🗂️ Estrutura</a> ·
  <a href="#limitacoes">📌 Limitações</a>
</p>

---

**UEMon** (*Unreal Engine Monitor*) é uma aplicação nativa e leve para Windows, escrita em **Rust** (`tao` + `wry` + Win32 `ToolHelp`), criada para acompanhar em tempo real o que está a ser compilado no Unreal Engine — sem depender de Electron, Node.js ou terminais abertos.

Identifica **quem disparou a compilação** (Codex, Antigravity, Claude, Visual Studio, Rider, Unreal Editor ou Terminal), mostra o progresso real `[x/y]` e os *workers* (`cl.exe`, `link.exe`, `ShaderCompileWorker.exe`), lê filas locais de build, apanha erros de compilação em tempo real e guarda histórico local.

---

<a id="funcionalidades"></a>
## ✨ Funcionalidades

| Área | O que faz |
| --- | --- |
| ⚡ **Deteção UE 5.x nativa** | Vigia `dotnet.exe` a executar `UnrealBuildTool.dll` / `AutomationTool.dll`, `UnrealBuildTool.exe`, `UnrealHeaderTool.exe`, `LiveCodingConsole.exe`, `cl.exe`, `link.exe`, `ShaderCompileWorker.exe` e `UnrealPak.exe` via Win32 `CreateToolhelp32Snapshot`. |
| 🧭 **Origem do pedido** | Sobe a árvore de processos (`PPID`) para identificar automaticamente se o build veio de **Codex**, **Antigravity**, **Claude**, **Visual Studio**, **Rider**, **Unreal Editor** ou **Terminal**. |
| 📋 **Canal de fila de espera** | Mostra builds paralelos/secundários do UBT e lê opcionalmente `Intermediate/BuildQueue/bulk.sqlite` em modo estritamente *read-only*. |
| 🚨 **Erros em tempo real** | Extrai o caminho exato de `-Log=...` (ou o `.log` mais recente em `Intermediate/BuildQueue/` e `%LOCALAPPDATA%\UnrealBuildTool\Log.txt`), faz *tail* incremental de passos `[x/y]` e captura erros `Cxxxx` / `LNKxxxx` com botão **Copiar**. |
| 🛠️ **Ações rápidas** | Botão **Abrir Log** (abre diretamente o ficheiro de log do build ativo) e **Matar Build** com confirmação em 2 cliques (`taskkill /T /F`). |
| 🔔 **System Tray dinâmico & Toasts** | Ícone tátil no relógio com indicador colorido por estado (ciano = C++, âmbar = shaders, vermelho = erro, verde = concluído), notificações nativas Windows (WinRT Toast), **Auto-Cápsula** opcional e **Arrancar com o Windows**. |
| 🪟 **Controlo de janela limpo** | `—` minimiza para a barra de tarefas do Windows; `×` recolhe para o System Tray (só encerra em *Tray → Sair*). Inclui modo **Demo** (`--demo`) para experimentar todos os estados sem compilar. |

---

<a id="comecar"></a>
## 🚀 Começar

### Pré-requisitos
- **Windows 10 / 11** (x64) com **WebView2 Runtime** (já incluído no Windows 11).
- **Rust (`rustup`)** com toolchain `stable-x86_64-pc-windows-msvc`.
- **Visual Studio Build Tools / MSVC** (já presente em qualquer máquina configurada para compilar Unreal Engine).

### Compilar em Release

```powershell
git clone https://github.com/Johnnyzao/uemon.git
cd uemon
cargo build --release
```

O executável final standalone é gerado em `target\release\uemon.exe` (cerca de **~4 MB**, com o ícone e a interface embutidos).

### Executar

```powershell
# Modo normal (vigia compilações reais no PC)
.\target\release\uemon.exe

# Iniciar minimizado no System Tray (usado no arranque com o Windows)
.\target\release\uemon.exe --minimized

# Modo Demo (pré-visualização imediata dos estados C++, Fila, Erros e Histórico)
.\target\release\uemon.exe --demo
```

---

<a id="como-funciona"></a>
## 🧠 Como funciona

<p align="center">
  <img src="docs/images/architecture.svg" alt="Fluxo de monitorização do UEMon" width="100%" />
</p>

1. **Snapshot leve de processos (`src/monitor.rs`):** usa `CreateToolhelp32Snapshot` (Win32 nativo) sem tocar em processos protegidos do sistema, contando workers (`cl.exe`, `link.exe`, `ShaderCompileWorker.exe`) e detetando `UnrealBuildTool.dll` via `dotnet.exe`.
2. **Leitura incremental de logs (`src/log_parser.rs`):** lê apenas os bytes novos do log ativo (`-Log=...` ou `Log.txt`), atualizando a barra `[step/total]`, a fase (`UHT → C++ → Link → Fim`), o ficheiro em curso e os erros do compilador/linker.
3. **Leitura segura da fila (`src/queue.rs`):** quando encontra `Intermediate/BuildQueue/bulk.sqlite`, abre a base de dados com `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX` para nunca bloquear scripts de fila.
4. **Interface nativa (`src/main.rs` + `assets/ui.html`):** janela frameless gerida por `tao` + `wry` (WebView2 nativo) ligada por IPC ao motor em Rust e sincronizada com o `tray-icon`.

---

<a id="configuracao"></a>
## ⚙️ Configuração

Na primeira execução, o **UEMon** cria automaticamente o ficheiro de configuração em:

```text
%LOCALAPPDATA%\uemon\UEMon\data\uemon.toml
```

Exemplo:

```toml
poll_interval_ms = 1000
show_toasts = true
always_on_top = true
auto_pill = true
watch_projects = [
  "C:\\Caminho\\Para\\O\\TeuProjetoUnreal"
]
ubt_log_paths = [
  "C:\\Users\\<user>\\AppData\\Local\\UnrealBuildTool\\Log.txt"
]
```

- `watch_projects`: opcional — projetos adicionais a vigiar para `Intermediate/BuildQueue/bulk.sqlite` mesmo em repouso (projetos em compilação ativa são detetados automaticamente pela linha de comandos).
- O histórico de compilações concluídas fica guardado em `%LOCALAPPDATA%\uemon\UEMon\data\history.json` (até 40 entradas).
- A opção **Arrancar com o Windows** regista `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\UEMon` com `--minimized`.

---

<a id="estrutura"></a>
## 🗂️ Estrutura

```text
uemon/
├── assets/
│   ├── ui.html            # Interface WebView2 embutida (painel + mini-ícone)
│   ├── uemon_icon.png     # Ícone master 1024x1024 (Monitor Mascot)
│   └── uemon.ico          # Ícone multi-resolução Windows (256/64/48/32/16)
├── docs/images/
│   ├── banner.svg         # Banner principal do repositório
│   └── architecture.svg   # Diagrama de arquitetura
├── src/
│   ├── main.rs            # Janela tao/wry, IPC e ciclo de eventos
│   ├── monitor.rs         # Snapshot Win32, origem por PPID e toasts
│   ├── log_parser.rs      # Tail incremental e parser de erros MSVC/LNK
│   ├── queue.rs           # Leitor read-only de Intermediate/BuildQueue/bulk.sqlite
│   ├── tray.rs            # System Tray dinâmico com badges de estado
│   ├── config.rs          # uemon.toml, history.json, Startup, Abrir Log e Matar Build
│   └── model.rs           # Tipos de estado, fases e origens
├── build.rs               # Embute uemon.ico nos metadados do executável Windows
├── Cargo.toml
└── LICENSE
```

---

<a id="limitacoes"></a>
## 📌 Limitações atuais

- **Apenas Windows:** usa Win32 `ToolHelp`, `K32GetProcessMemoryInfo`, WebView2 e WinRT Toast.
- **Shaders sem contagem total exata:** o `ShaderCompileWorker.exe` não escreve um contador `[x/y]` unificado no log do UBT, pelo que o UEMon mostra os *workers* ativos e o tempo decorrido.
- **Dependência de WebView2:** pré-instalado no Windows 11; em sistemas Windows 10 mais antigos pode exigir a instalação do Microsoft Edge WebView2 Runtime.

---

## 📄 Licença

Distribuído sob licença [MIT](LICENSE).
