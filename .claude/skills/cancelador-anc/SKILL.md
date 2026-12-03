---
name: cancelador-anc
description: Como funciona o cancelador com fase oposta do programa (src/anc.rs, src/audio.rs), a detecção informativa (src/analysis.rs) e o dataset de amostras, com as armadilhas já encontradas. Use ao mexer no cancelador, na calibração, nos parâmetros de adaptação, na detecção ou na coleta de dados para treino.
---

# Cancelador com fase oposta

## Decisão do usuário (não reverter)
O usuário quer **cancelamento com fase oposta** e acha ruído branco/rosa/marrom chato de ouvir. A versão
de mascaramento (ruído colorido) foi removida em 2026-12-03 depois de ele testar e reprovar. Não proponha
mascaramento de novo. Se o cancelamento render pouco num caso, diga com números (atenuação no painel) e
ofereça melhorias do próprio cancelador ou de hardware.

## Pipeline
mic e saída a 16 kHz (`audio::RATE`) → callback de entrada copia o canal 0 para DOIS ring buffers
(análise e cancelador; o do cancelador tem pré-buffer fixo de 512 amostras) → callback de saída roda
`Anc::process` amostra a amostra → alto-falante. Controles chegam por atômicos (`AncControl`), o status
sai por `try_lock`. Nada de alocação, lock bloqueante ou IO nos callbacks.

## Algoritmo (`src/anc.rs`)
FxLMS de realimentação com IMC, um microfone: `d̂ = e − ŝ*y`, `y = w*d̂`, `w −= μ·e·x'/‖x'‖²`.
- Calibração (só quando o usuário pede): 0,5 s de silêncio + 6 s de ruído branco em `calib_level_db`,
  gravados; numa thread à parte, correlação cruzada por FFT acha a latência (até 500 ms) e NLMS offline
  (4 passadas) ajusta um FIR de 512 taps em volta dela. Qualidade < 3 dB → recusada com aviso.
- Primeiro teste real (2026-12-03, HDMI + SoloCast): a versão antiga (janela de 128 ms) calibrou com
  qualidade -0,1 dB, divergiu 11 vezes e só tocou o mic filtrado ("feedback"). Por isso existem a
  recusa de calibração, a pausa quando piora (> 1,5 dB por 3 s) e a invalidação em underrun.
- Ligar: 2 s medindo o ruído (baseline, saída muda) → cancela; atenuação = baseline − mic atual.
- Guard: >5% de amostras saturando em 0,25 s ou NaN → zera `w`, μ pela metade, `resets += 1`.
- `ŝ` vale só na sessão: reiniciar o programa ou trocar dispositivo (`invalidate`) exige recalibrar.
- Teste `anc::tests::cancela_zumbido_simulado`: zumbido 60/120/180 Hz, latência 40 ms → mede 40,06 ms
  e atenua ~6 dB; `mede_latencia_grande_como_hdmi` cobre 180 ms. Mudou o algoritmo? Rode e compare.

## Limites físicos
Ver skill `fisica-do-ruido`: funciona em grave/periódico, numa zona pequena em volta do microfone;
latido e chuva rendem pouco. HDMI/Bluetooth somam latência; analógica/USB é melhor.

## Detecção (informativa) e eventos
Latido por energia (400 Hz–4 kHz, rápido vs. fundo adaptativo); chuva por média lenta em 2–8 kHz vs. um
fundo que desce em 5 s e sobe em 10 min; YAMNet gera eventos quando uma categoria passa de 0,5. Tudo com
`action: "detectado"`. Durante a calibração (`AncControl.busy`) não há detecção nem gravação: o microfone
está ouvindo o chiado de teste.

## Dataset
`~/.local/share/mascarador/clips/<id>.wav` + `<id>.json` (`ClipMeta`). `gain_db[]` agora é o nível do
anti-ruído; em amostras antigas era o mascaramento (elas têm `masking_color`). Gravações podem conter
vozes: só locais. Poda remove só as SEM rótulo mais antigas.
