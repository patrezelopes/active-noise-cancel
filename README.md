# smart-noise-masker (Mascarador)

Mascaramento adaptativo de ruído externo (chuva, latidos) para um quarto, em Rust.
O programa escuta o microfone, detecta os eventos e toca ruído rosa/marrom/branco
pelos monitores, subindo o volume quando precisa e descendo devagar quando o
ambiente acalma. A configuração é feita por um painel web local.

> Por que mascarar e não cancelar? Chuva e latido são imprevisíveis e o
> cancelamento ativo só funciona numa bolha de poucos centímetros em volta do
> microfone. Mascarar funciona no quarto inteiro e não depende de latência.
> O estudo de cancelamento ativo (FxLMS) que levou a essa conclusão está em
> [`estudos/anc/`](estudos/anc/).

**Requisitos:** Linux com PipeWire ou PulseAudio (`pactl` para trocar
dispositivos), Rust estável, um microfone e alto-falantes.

## Uso

```bash
cargo build --release
./target/release/mascarador --list-devices                 # ver dispositivos
./target/release/mascarador          # usa o microfone e a saída padrão do sistema
# abra http://127.0.0.1:8080
```

1. Ajuste o volume físico dos monitores num nível confortável.
2. No painel, clique **Calibrar agora** num momento calmo (~12 s; toca ruído no
   volume máximo configurado).
3. Ajuste sensibilidade e volumes observando os medidores.

Microfone e saída podem ser trocados no painel (`input_device`/`output_device`
na config; `null` = padrão do sistema). A troca usa o `pactl` para mover os
streams do programa no PipeWire/PulseAudio, sem reabri-los, e apaga a
calibração: calibre de novo depois de trocar. `react` escolhe quais sons sobem o
volume (o detector por energia usa `latido` e `chuva`).

O painel só escuta em `127.0.0.1`. Configuração em `~/.config/mascarador/config.json`.

### Rodar sempre em segundo plano (systemd do usuário)

```ini
# ~/.config/systemd/user/mascarador.service
[Unit]
Description=Mascarador de ruído
After=pipewire.service

[Service]
ExecStart=/caminho/para/smart-noise-masker/target/release/mascarador
Restart=on-failure

[Install]
WantedBy=default.target
```

```bash
systemctl --user enable --now mascarador
```

## Como funciona

- **Espectro:** FFT de 1024 pontos (Hann, salto 512) no microfone.
- **Latido:** energia em 400 Hz–4 kHz subindo `bark_sensitivity_db` acima de um
  fundo que se adapta. O volume fica alto por `bark_hold_s` após o último latido.
- **Chuva:** média lenta (4 s) da energia em 2–8 kHz comparada com o ambiente
  calmo medido na calibração.
- **Classificador (YAMNet):** o áudio é reamostrado para 16 kHz e, a cada
  0,48 s, o último 0,96 s passa pelo YAMNet (521 classes do AudioSet, via
  `tract-onnx`, ~4 ms por inferência). O painel recebe os scores das categorias
  latido, chuva, voz, porta, trânsito e calmo em `classifier` do
  `/api/status`. O modelo fica em `models/yamnet/` (ou `--model-dir`, ou
  `~/.local/share/mascarador/models/yamnet`); sem ele o programa funciona sem
  classificador.
- **Realimentação:** o microfone também ouve o mascaramento. A calibração mede
  quanto de cada cor de ruído volta para o microfone, e esse valor é subtraído
  antes da detecção. Sem isso o programa subiria o volume sozinho.

## Dados para treino (fase 2)

Em `~/.local/share/mascarador/clips/`, um par por amostra:

- `<id>.wav`: mono, 16 bits, taxa nativa do microfone.
- `<id>.json`:

| campo | significado |
|---|---|
| `triggers` | o que disparou: `latido`, `chuva`, `fundo`, `manual` |
| `suggested` | rótulo sugerido pelo detector simples (ou pelo YAMNet, se o detector não sugerir) |
| `label` | rótulo confirmado no painel: `latido`, `chuva`, `normal`, `voz`, `outro` ou `null` |
| `gain_db[]` | volume do mascaramento tocando durante a gravação (a cada `timeline_step_s`) |
| `bark_score_db[]`, `rain_excess_db[]` | saída do detector na mesma linha do tempo |
| `masking_color` | cor do ruído tocando |
| `yamnet` | top 5 classes do AudioSet com o maior score visto durante a amostra |

O áudio contém o mascaramento que estava tocando. Use `gain_db` para descartar
ou ponderar trechos com mascaramento alto, ou para gerar dados aumentados.
As amostras **sem rótulo** mais antigas são apagadas ao passar de `max_storage_mb`;
as rotuladas nunca são apagadas automaticamente.

## Estrutura

- `src/`: programa (áudio, análise, classificador, painel, amostras).
- `web/`: painel (Bootstrap 5.3 e Bootstrap Icons embutidos em `web/vendor/`).
- `models/yamnet/`: modelo YAMNet em ONNX.
- `estudos/anc/`: estudo de cancelamento ativo de ruído (FxLMS), com simulador.
- `.claude/`: skills, agents e regras usados no desenvolvimento com o Claude Code.

## Créditos e licenças de terceiros

- YAMNet (Google, treinado no AudioSet), conversão ONNX da Qualcomm AI Hub
  (`qualcomm/YamNet`); licenças em `models/yamnet/LICENSE`.
- Bootstrap e Bootstrap Icons (MIT); licenças em `web/vendor/`.
