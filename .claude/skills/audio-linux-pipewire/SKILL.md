---
name: audio-linux-pipewire
description: Como o programa fala com o áudio no Linux (cpal + ALSA + PipeWire) e como testar sem incomodar o usuário. Use ao mexer em src/audio.rs ou src/devices.rs, ao escolher microfone/saída, ao depurar "o microfone não capta nada", ou antes de rodar o programa para testar.
---

# Áudio no Linux com cpal + PipeWire

## Dispositivos
- O cpal usa o host ALSA. Use o dispositivo **`default`** (ou `pulse`): ele passa pelo PipeWire e cai no
  padrão do sistema. **Nunca** abra `hw:CARD=…`/`hdmi:CARD=…` diretamente: acessa a placa em modo
  exclusivo e pode travar o som dos outros programas.
- Para usar um dispositivo específico SEM recriar os streams: os streams do processo aparecem no PipeWire
  como sink-input/source-output com `application.process.id == PID`; mova com
  `pactl move-sink-input <idx> <sink>` / `pactl move-source-output <idx> <source>`. Os nós aparecem de
  forma assíncrona: tente por alguns segundos depois de abrir os streams.
- Listagem: `pactl -f json list sinks|sources` (exclua `*.monitor`). O campo `description` pode vir
  `null`: pegue um nome legível em `properties` (`device.description`, `node.description`, `node.nick`).
- Trocar de dispositivo invalida a calibração (o acoplamento depende do par mic/alto-falante): limpe-a.

## Setup do usuário (verificado em 2026-12-03)
- Saída padrão: `alsa_output.pci-0000_05_00.1.hdmi-stereo` = HDMI do monitor, que alimenta os monitores
  de áudio Edifier.
- Microfone padrão: HyperX SoloCast (USB). **Ele tem mute por toque no topo (LED vermelho)**: mutado,
  ele envia zeros exatos → o painel mostra -120 dB em todas as bandas mesmo com `pactl` dizendo
  "Mute: não". Primeira coisa a checar quando o nível está em -120 dB.
- Taxa nativa reportada pelo `default`: 44100 Hz.

## Testar sem incomodar
- O usuário tem uma instância rodando na porta 8080: não mate. Teste em outra porta com config e dados
  temporários e o cancelamento desligado:
  `echo '{"enabled": false}' > $T/config.json; ./target/release/mascarador --port 18080 --config $T/config.json --data-dir $T/data & PID=$!`
- **Nunca rode a calibração** nem ligue o cancelamento em teste: tocam som nos alto-falantes do usuário.
- Os streams abrem a 16 kHz (`audio::RATE`); o PipeWire reamostra. `audio_underruns` no status deve ficar em 0.
- Encerre por `kill $PID`. **Não use `pkill -f mascarador`** dentro de um comando que contenha essa string:
  ele mata o próprio shell do comando (aconteceu).
- O `cpal` imprime ruído de ALSA/JACK no stderr ao enumerar dispositivos; filtre com
  `grep -v -E "ALSA|Jack|jack|Cannot connect"`.
