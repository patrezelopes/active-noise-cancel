# Mascarador

Mascaramento adaptativo de ruído externo (chuva, latidos) num quarto: escuta o microfone, classifica o som
(detector por energia + YAMNet), toca ruído rosa/marrom/branco pelos monitores e expõe um painel local em
`http://127.0.0.1:8080`. `estudos/anc/` é o estudo de cancelamento ativo (FxLMS), mantido como referência:
veja a skill `fisica-do-ruido` para saber por que o caminho principal é mascarar.

## Comandos
- `cargo build --release` · `cargo test --release`
- `./target/release/mascarador --list-devices`
- Testes manuais: SEMPRE em porta própria com config `{"enabled": false}` e dados temporários
  (skill `audio-linux-pipewire`). Nunca rode a calibração sem o usuário pedir: toca ruído alto.

## Regras
- Commits e PRs em português, com o usuário como autor, SEM o Claude como autor/coautor e SEM
  `Co-Authored-By` ou qualquer linha de atribuição (detalhes em `.claude/rules/commits.md`).
- Nada de alocação, lock ou IO nos callbacks de áudio; inferência só na thread do classificador.
- Painel: Bootstrap 5.3 padrão, sem "cara de IA" (agent `painel-bootstrap`), funcionando offline.
- Amostras gravadas podem conter vozes: ficam só locais.

## Skills e agents
- Skills em `.claude/skills/`: `fisica-do-ruido`, `audio-linux-pipewire`, `mascaramento-adaptativo`, `yamnet-rust`.
- Agents em `.claude/agents/`: `revisor-audio` (revisão de DSP/tempo real), `painel-bootstrap` (UI),
  `ml-sons` (YAMNet, dataset, modelo próprio).
