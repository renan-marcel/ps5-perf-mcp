# ps5-perf-mcp

Servidor **MCP Streamable HTTP nativo rodando direto no PS5** para telemetria de memória direta/flexível, temperatura de CPU/SoC, processos por RSS e detecção automática de vazamentos de memória — **100% em Rust `#![no_std]`** sobre [`renan-marcel/ps5-mcp-core`](https://github.com/renan-marcel/ps5-mcp-core) e [`renan-marcel/PS5_PayloadSDK`](https://github.com/renan-marcel/PS5_PayloadSDK).

Parte da [**PS5 MCP Suite**](https://renan-marcel.github.io/ps5-mcp-suite/).

## Destaques

- **Zero instalação no PC**: envie `ps5-perfd.elf` para o PS5 (`:9021`) e conecte seu agente direto em **`http://IP_DO_PS5:9099/mcp`** com `Authorization: Bearer SEU_PIN` ou `X-PIN: SEU_PIN`.
- **Dashboard Web ao vivo (`http://IP_DO_PS5:9099/`)**: acompanha RAM direta livre, RAM flexível disponível, temperaturas de CPU/SoC e processos em tempo real no navegador.
- **Detecção de vazamento de memória (Baseline Diff)**: salve um baseline antes de uma cena (`ps5_perf_baseline_set`) e compare depois (`ps5_perf_baseline_diff`) para receber deltas exatos em bytes e flag `leak_warning`.
- **Ring-buffer em memória (64 amostras)**: coleta automática a cada 5 segundos sem gravar nada no SSD do PS5.

## Ferramentas MCP (`/mcp`)

| Tool | Descrição |
| :--- | :--- |
| `ps5_perf_snapshot` | Snapshot ao vivo: RAM direta/flexível, temperaturas CPU/SoC, uptime, núcleos e contagem de processos. |
| `ps5_perf_processes` | Top N processos ordenados por RSS com filtro opcional por nome (`search`, `limit`). |
| `ps5_perf_baseline_set` | Salva o estado atual como baseline nomeado na memória do daemon. |
| `ps5_perf_baseline_diff` | Compara o estado atual contra o baseline e sinaliza vazamentos acima de `leak_threshold_mb`. |
| `ps5_perf_history` | Estatísticas (`min`/`max`) e histórico recente das últimas até 64 amostras do ring-buffer. |

## Como Conectar (Zero Instalação no PC)

```shell
# Claude Code
claude mcp add --scope user --transport http ps5-perf http://IP_DO_PS5:9099/mcp --header "Authorization: Bearer SEU_PIN"

# Codex CLI
codex mcp add ps5-perf --url http://IP_DO_PS5:9099/mcp --bearer-token-env-var PS5_PERF_PIN
```

## Compilação e Testes

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
.\build.ps1
```

## Licença

[GPL-3.0-only](LICENSE.txt)
