---
name: yamnet-rust
description: Como o classificador de sons YAMNet roda em Rust no programa (modelo, frontend log-mel, categorias) e como evoluir para o modelo próprio. Use ao mexer em src/yamnet.rs, src/classifier.rs, models/yamnet, nas categorias de som ou ao começar o treino do modelo da fase 2.
---

# YAMNet em Rust

## Modelo
- `models/yamnet/`: conversão ONNX da Qualcomm AI Hub (`qualcomm/YamNet`, v0.68.0, float; port PyTorch
  `torch_audioset`), `yamnet.onnx` + pesos externos `yamnet.data` (carregue pelo caminho), `labels.txt`
  (521 classes do AudioSet, índice = linha − 1), `LICENSE`.
- Entrada `audio` [1,1,96,64] (patch log-mel), saída `class_scores` [1,521]. Inferência com `tract-onnx`
  (Rust puro): sem ONNX Runtime, binário autocontido.

## Frontend (tem que ser idêntico ao YAMNet original)
16 kHz mono → STFT janela 400 (25 ms) Hann periódica, salto 160 (10 ms), FFT 512, sem padding no fim →
magnitude → matriz mel de `tf.signal.linear_to_mel_weight_matrix` (64 bandas, 125–7500 Hz, mel HTK
`1127·ln(1+f/700)`, triângulos no domínio mel, bin DC zerado) → `ln(mel + 0.001)` → patches de 96
quadros (0,96 s) a cada 48 (0,48 s). O microfone é 44,1/48 kHz: reamostrar para 16 kHz (FIR passa-baixa
~7,6 kHz + interpolação linear basta para classificar).
Validação de sanidade: seno de 1 kHz → "Sine wave"; ruído branco → "White noise"; silêncio → "Silence".

## Categorias do programa (score = máximo das classes do grupo)
latido (Dog, Bark, Yip, Howl, Bow-wow, Growling, Whimper (dog)) · chuva (Rain, Raindrop, Rain on surface,
Thunderstorm) · voz (Speech, Conversation, Shout, Laughter, …) · porta (Door, Slam, Knock, Bang, …) ·
transito (Vehicle, Car, Traffic noise, roadway noise, …) · calmo (Silence). Atenção: vários nomes do
AudioSet têm vírgula interna ("Traffic noise, roadway noise").

## Regras
- Inferência numa thread própria, nunca no callback de áudio nem bloqueando a análise.
- Durante a calibração do cancelador o mic ouve ruído branco e o YAMNet marca "White noise"/"Static":
  a análise ignora tudo enquanto `AncControl.busy`. Ruído branco forte também vira "Waterfall"/"Water":
  essas classes nas decisões.
- Latência de decisão ~0,5–1 s: o detector por energia dispara na hora e o YAMNet CONFIRMA ou VETA
  (ex.: voz marcada como "ignorar" → libera o volume antes do fim do "manter").

## Fase 2: modelo próprio
Use o YAMNet como extrator: os embeddings de 1024 dims (penúltima camada) de cada patch + os rótulos
confirmados no painel → um classificador pequeno (logística/MLP) treinado localmente. Precisa de
~300 amostras rotuladas, com negativos ("normal", "voz", "outro"). Descarte ou pondere trechos com
`gain_db` alto (o anti-ruído, ou o mascaramento nas amostras antigas, está no áudio).
