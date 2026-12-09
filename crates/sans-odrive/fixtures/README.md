# ODrive fixtures

## `odrive-mini-endpoints-2026-11-10.json`

The flattened endpoint schema the read-only board check on 2026-11-10 (#57) read from the MKS ODrive Mini. The descriptor tests compare against it, and the fake Fibre device takes its value sizes from it. Other evidence from that check, such as the identity capture, stays in `crates/sans-core/test-results/`.

## `descriptor-RECONSTRUCTED-2026-11-10.json`

**This is a reconstruction, not a captured byte stream.** No raw endpoint-0 bytes were saved during the read-only board check on 2026-11-10 (#57). That check stored only the flattened schema, [`odrive-mini-endpoints-2026-11-10.json`](odrive-mini-endpoints-2026-11-10.json), which lives beside it.

The file was rebuilt offline from that flattened capture by `descriptor-reconstruction.py`, which reads only the captured file. It uses the upstream Fibre JSON layout: a root array, members in ID order, objects as name, type and members, properties as name, ID, type and access, and functions with inputs and outputs.

- Length: 38157 bytes.
- SHA-256: `6035e5f8f15addcbea8309597e590143e4a2b23af1f4255bd4652ea7ef1e7625`.
- CRC16 (polynomial `0x3D65`, initial value `1`, MSB first, no final XOR): `39744`, the trailer value the board reported.

A 16-bit check can collide, so the matching CRC makes byte identity very likely but does not prove it. #60 should save the raw descriptor on first supervised contact and replace this file.

The fake Fibre device in `src/fake_fibre.rs`, behind the `test-support` feature, serves this file. Tests that pass against it show host behaviour against upstream semantics, not what the vendor build does.
