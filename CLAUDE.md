# Mascarador (cancelador de ruído com fase oposta)

Cancelador de ruído com fase oposta: escuta o microfone e emite o anti-ruído (FxLMS de realimentação) pelos
alto-falantes; classifica o que está soando (detector por energia + YAMNet, só informativo) e expõe um painel
local em `http://127.0.0.1:8080`. O usuário NÃO quer ruído branco/rosa/marrom (mascaramento foi testado e
removido). `estudos/anc/` é o estudo original do algoritmo, com simulador.

## Comandos
- `cargo build --release` · `cargo test --release`
- `./target/release/mascarador --list-devices`
- Testes manuais: SEMPRE em porta própria com config `{"enabled": false}` e dados temporários
  (skill `audio-linux-pipewire`). Nunca rode a calibração nem ligue o cancelamento sem o usuário pedir:
  ambos tocam som nos alto-falantes dele.

## Regras
- Commits e PRs em português, com o usuário como autor, SEM o Claude como autor/coautor e SEM
  `Co-Authored-By` ou qualquer linha de atribuição (detalhes em `.claude/rules/commits.md`).
- Nada de alocação, lock ou IO nos callbacks de áudio (o cancelador roda no callback de saída);
  inferência só na thread do classificador.
- Painel: Bootstrap 5.3 padrão, sem "cara de IA" (agent `painel-bootstrap`), funcionando offline.
- Amostras gravadas podem conter vozes: ficam só locais.

## Skills e agents
- Skills em `.claude/skills/`: `fisica-do-ruido`, `audio-linux-pipewire`, `cancelador-anc`, `yamnet-rust`.
- Agents em `.claude/agents/`: `revisor-audio` (revisão de DSP/tempo real), `painel-bootstrap` (UI),
  `ml-sons` (YAMNet, dataset, modelo próprio).
