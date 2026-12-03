---
name: fisica-do-ruido
description: Limites físicos de cancelamento ativo (ANC) vs. mascaramento de ruído. Use antes de propor ou avaliar qualquer abordagem para "eliminar" um som num ambiente, ao mexer em estudos/anc, ou quando alguém sugerir "inverter o som do microfone".
---

# Física do ruído: quando cancelar e quando mascarar

## Conclusões que já foram verificadas neste projeto

1. **"Inverter o som" é inversão de FASE (polaridade), não de frequência.**
2. **Latência mata o cancelamento direto.** O som anda ~34 cm/ms. PC nativo: 5–20 ms de latência
   mic→alto-falante (PipeWire com buffers pequenos; o padrão costuma dar 20–80 ms); navegador: 30–100 ms.
   Quando o anti-ruído sai, a onda já passou. O modo `invert` de `estudos/anc` existe só para demonstrar isso.
3. **A zona de silêncio é pequena**, ~1/10 do comprimento de onda em volta do microfone de erro,
   mesmo com latência zero:

   | Frequência | Zona de silêncio |
   |---|---|
   | 100 Hz | ~30 cm |
   | 500 Hz | ~7 cm |
   | 2 kHz | ~2 cm |

   Fora dela o anti-ruído pode SOMAR com o ruído. Por isso ANC funciona em fone, cabine de carro e duto,
   não num quarto.
4. **O que dá para cancelar com latência de PC:** só ruído PERIÓDICO/tonal (zumbido de rede, ventoinha,
   motor), porque ele é previsível. FxLMS de realimentação com IMC, em `estudos/anc`:
   - calibra o caminho secundário (alto-falante→ar→mic, INCLUINDO a latência do sistema) tocando ruído branco;
   - simulação: zumbido 60/120/180 Hz + tom de 237 Hz, latência de 40 ms → ~14 dB em 60 s
     (`cargo run --release -- sim`), com `mu=1e-4`, `calib_level=0.3`, 2048 taps no caminho
     secundário e 256 no controle, a 16 kHz. Passos maiores divergem (o guard zera os pesos e reduz μ).
5. **Chuva (banda larga aleatória) e latido (impulsivo, 500 Hz–4 kHz) não são canceláveis**, nem por fones
   caros. Mascaramento (ruído colorido) contorna isso, mas **o usuário testou e rejeitou**: acha ruído
   branco/rosa/marrom chato e quer fase oposta. Não proponha mascaramento de novo; seja honesto sobre o
   que o cancelamento rende nesses sons, mostrando a atenuação medida.

## Como aplicar
- Ao avaliar resultados, classifique o ruído: tonal/periódico → o ANC pode atenuar bem perto do microfone;
  aleatório/impulsivo → espere pouco e diga isso com números; isolamento passivo continua valendo como dica.
- Hardware de baixa latência (ESP32-S3/Teensy/STM32 com I2S, <1 ms) + microfone de referência perto da
  fonte (ganha ~3 ms por metro) é o único caminho sério para ANC não periódico.
- Acima de ~500 Hz, isolamento passivo (vedar janela, vidro laminado, forro com lã de rocha) ganha do ANC.
