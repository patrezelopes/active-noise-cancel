# Cancelador de ruído com fase oposta (Mascarador)

Cancelamento ativo de ruído em Rust: o programa escuta o microfone e emite pelos
alto-falantes o **anti-ruído**, o som captado em fase oposta, gerado por um filtro
adaptativo (FxLMS de realimentação) que aprende continuamente. Não toca ruído
branco, rosa ou marrom. Um painel web local mostra quanto está sendo cancelado,
o espectro e o que está soando (latido, chuva, voz…), reconhecido pelo YAMNet.

**Requisitos:** Linux com PipeWire ou PulseAudio (`pactl` para trocar
dispositivos), Rust estável, um microfone e alto-falantes.

## Estado do projeto (pausado em 2026-12-03)

Testado no setup original (PC com PipeWire, microfone USB, saída HDMI/USB, fone):
a latência medida entre alto-falante e microfone ficou entre ~100 e 330 ms. Com isso
o cancelamento de latidos não é possível: o latido (~200 ms) termina antes de o
anti-ruído chegar, e cada latido tem uma onda diferente, então uma inversão
"prevista" soma em vez de subtrair. O programa recusa calibrações ruins e pausa
se o cancelamento piorar o som, em vez de tocar eco do microfone.

Um cenário melhor para retomar precisa de pelo menos um destes:
- **latência de poucos milissegundos** entre microfone e alto-falante (hardware de
  áudio dedicado ou buffers mínimos sem HDMI/Bluetooth);
- **microfone de erro colado ao ouvido** (dentro da concha de um fone) quando o
  anti-ruído sai por fone;
- **microfone de referência mais perto da fonte** do que o ouvinte, para ganhar
  tempo (~3 ms por metro) num esquema feedforward.

## Uso

```bash
cargo build --release
./target/release/mascarador          # usa o microfone e a saída padrão do sistema
# abra http://127.0.0.1:8080
```

1. **Posicione o microfone onde fica a sua cabeça.** O cancelamento acontece numa
   região pequena em volta do microfone.
2. Deixe os alto-falantes num volume médio e clique em **Calibrar**. Durante
   ~8 s o programa toca um chiado baixo para medir o caminho alto-falante → microfone,
   incluindo a latência do sistema de áudio. Refaça se mover o microfone ou os
   alto-falantes, mudar o volume físico ou trocar de dispositivo, e sempre que
   reiniciar o programa.
3. Ligue o **Cancelamento**. O programa mede o ruído por 2 s em silêncio e começa
   a cancelar; o painel mostra a atenuação em dB em relação a essa medição.

Microfone e saída podem ser trocados no painel (o `pactl` move os streams no
PipeWire sem reabri-los). O painel só escuta em `127.0.0.1`. Configuração em
`~/.config/mascarador/config.json`.

### O que esperar

O cancelamento com fase oposta funciona melhor em ruído **grave e repetitivo**
(zumbido, ventoinha, motor, compressor), porque o filtro consegue prever a onda
apesar da latência do computador. Sons imprevisíveis e agudos (latidos, chuva)
são cancelados pouco ou nada, e longe do microfone o anti-ruído pode somar com o
ruído em vez de subtrair. A atenuação no painel é medida no microfone: use-a para
avaliar o resultado no seu ambiente. Saídas com muita latência (HDMI, Bluetooth)
pioram o resultado; prefira uma saída analógica ou USB.

### Rodar sempre em segundo plano (systemd do usuário)

```ini
# ~/.config/systemd/user/mascarador.service
[Unit]
Description=Cancelador de ruído
After=pipewire.service

[Service]
ExecStart=/caminho/para/o/repositorio/target/release/mascarador
Restart=on-failure

[Install]
WantedBy=default.target
```

```bash
systemctl --user enable --now mascarador
```

## Como funciona

- **Áudio:** microfone e saída a 16 kHz. O callback de entrada copia o microfone
  para dois ring buffers (cancelador e análise). Todo o cancelamento roda no
  callback de saída, com um atraso fixo de 512 amostras entre microfone e
  cancelador, para a latência ficar constante dentro da sessão.
- **Cancelador (`src/anc.rs`):** FxLMS de realimentação com controle por modelo
  interno, um único microfone:
  - o microfone mede `e = d + s*y` (ruído + anti-ruído que chegou);
  - o ruído é reconstruído como `d̂ = e − ŝ*y`;
  - o anti-ruído é `y = w*d̂`;
  - `w` se adapta por NLMS com a referência filtrada por `ŝ`.

  Na calibração, a latência é medida por correlação cruzada (até 500 ms) e `ŝ`
  vira um FIR de 512 coeficientes em volta desse atraso. Calibração que explica
  menos de 3 dB do microfone é recusada; se o cancelamento piorar o microfone por
  3 s, ou o áudio perder amostras, ele pausa e pede nova calibração. Se o filtro divergir,
  ele é zerado e o passo de adaptação cai pela metade (`resets` no painel). A
  saída é limitada em `anc.max_out_db`.
- **Detecção (informativa):** latido por energia em 400 Hz–4 kHz acima de um
  fundo adaptativo; chuva por média lenta em 2–8 kHz acima de um fundo lento.
- **Classificador (YAMNet):** a cada 0,48 s, o último 0,96 s passa pelo YAMNet
  (521 classes do AudioSet, via `tract-onnx`, ~4 ms por inferência). O painel
  mostra latido, chuva, voz, porta, trânsito e calmo.
- **Estudo e simulador:** `estudos/anc/` tem a versão original do algoritmo com
  um simulador (`cargo run --release -- sim`); `src/anc.rs` tem um teste que
  simula zumbido com 40 ms de latência e exige atenuação.

## Dados para treino

Amostras curtas são gravadas quando há latido ou chuva, e de vez em quando um
trecho calmo, em `~/.local/share/mascarador/clips/`, um par por amostra:

- `<id>.wav`: mono, 16 bits.
- `<id>.json`:

| campo | significado |
|---|---|
| `triggers` | o que disparou: `latido`, `chuva`, `fundo`, `manual` |
| `suggested` | rótulo sugerido pelo detector ou pelo YAMNet |
| `label` | rótulo confirmado no painel: `latido`, `chuva`, `normal`, `voz`, `outro` ou `null` |
| `gain_db[]` | nível do anti-ruído tocando durante a gravação (nas amostras antigas, do mascaramento) |
| `bark_score_db[]`, `rain_excess_db[]` | saída do detector na mesma linha do tempo |
| `yamnet` | top 5 classes do AudioSet com o maior score visto durante a amostra |

As amostras **sem rótulo** mais antigas são apagadas ao passar de
`max_storage_mb`; as rotuladas nunca são apagadas automaticamente. Elas podem
conter vozes da casa e ficam só no computador.

## Estrutura

- `src/`: programa (áudio, cancelador, análise, classificador, painel, amostras).
- `web/`: painel (Bootstrap 5.3 e Bootstrap Icons embutidos em `web/vendor/`).
- `models/yamnet/`: modelo YAMNet em ONNX.
- `estudos/anc/`: estudo original do cancelador, com simulador.
- `.claude/`: skills, agents e regras usados no desenvolvimento com o Claude Code.

## Créditos e licenças de terceiros

- YAMNet (Google, treinado no AudioSet), conversão ONNX da Qualcomm AI Hub
  (`qualcomm/YamNet`); licenças em `models/yamnet/LICENSE`.
- Bootstrap e Bootstrap Icons (MIT); licenças em `web/vendor/`.
