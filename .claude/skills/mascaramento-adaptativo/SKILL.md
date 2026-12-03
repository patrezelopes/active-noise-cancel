---
name: mascaramento-adaptativo
description: Como funciona o detector e o controle de volume do mascarador, armadilhas já encontradas e o formato do dataset de amostras. Use ao mexer em src/analysis.rs, src/dsp.rs, src/clips.rs, na calibração, nos parâmetros de detecção ou na coleta de dados para treino.
---

# Mascaramento adaptativo

## Pipeline
mic (cpal, callback só copia o canal 0 para um ring buffer) → thread de análise (FFT 1024, Hann,
salto 512) → detectores → volume alvo → suavização (subida rápida, descida lenta) → ganho publicado num
`AtomicU32` → callback de saída gera ruído com esse ganho. Nada de alocação, lock ou IO nos callbacks.

## Detectores (fase 1, por energia)
- **Latido**: energia em 400 Hz–4 kHz; `rápido` (τ 30 ms) vs. `fundo` (desce com τ 0,5 s, sobe com τ 8 s).
  Score = rápido − fundo; dispara acima de `bark_sensitivity_db`; mantém por `bark_hold_s` (cães latem em série).
- **Chuva**: média lenta (τ 4 s) da energia em 2–8 kHz comparada com o ambiente calmo da calibração,
  com histerese de 2 dB. O nível não é atualizado durante latidos (as faixas se sobrepõem).
- Fase 1 confunde latido com porta, panela e voz alta. O classificador YAMNet e depois o modelo próprio
  resolvem isso; rotular essas amostras como "outro"/"voz" é o que gera os exemplos negativos.

## Armadilhas já encontradas (não repetir)
- **Realimentação**: o microfone ouve o próprio mascaramento. A calibração mede o acoplamento por cor de
  ruído (potência no mic / potência de saída, por faixa) e ele é subtraído antes da detecção. Use o
  MÁXIMO do ganho nos últimos ~200 ms para compensar a latência saída→mic; limite a parte externa a
  ≥10% da medida. Sem isso o volume sobe sozinho.
- **Latido falso na abertura**: o fundo começava em -100 dB. Inicialize fundo e rápido com o primeiro valor
  medido e acompanhe com τ 0,3 s nos dois sentidos durante os 3 s de aquecimento.
- **Normalização do ruído**: RMS ≈ 1 para as três cores (branco ×1,732; rosa Paul Kellet ×0,5694;
  marrom ×17,46), validado em `dsp::tests::noise_rms_is_about_one`. Assim o ganho em dB = nível em dBFS.
  Mudou o gerador? Rode o teste e reajuste as constantes.
- Volume em dB parte de -70 ao "ligar", senão a subida exponencial em dB demora demais.

## Dataset (fase 2)
`~/.local/share/mascarador/clips/<id>.wav` (mono, 16 bits, taxa do mic) + `<id>.json` (`ClipMeta`):
`triggers` (latido/chuva/fundo/manual), `suggested`, `label` (latido, chuva, normal, voz, outro),
linha do tempo de `gain_db`/`bark_score_db`/`rain_excess_db`, `masking_color` e (com o classificador)
`yamnet` (top classes). **O áudio contém o mascaramento tocando**: use `gain_db` para descartar ou
ponderar trechos. Poda remove só as SEM rótulo mais antigas acima de `max_storage_mb`.
Gravações podem conter vozes da casa: ficam só locais (LGPD).
