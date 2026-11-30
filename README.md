# ampc-common
ampc-common repository provides Rust utilities that can be reused by any AMPC setup.

## Five-party protocol primitives

The ORBIT5 path uses the five roles `0..5`, degree-two Shamir iris shares, and
3-of-5 replicated shares (`RssShare`) with six components per party. The comparison
primitives compose as follows:

1. Preprocess query shares with `multiply_lagrange_coeffs_5_parties`. Local dot
   products then form a five-of-five additive sharing modulo 2^16.
2. Use `reshare_five_to_three_party_additive` with pairwise PRF keys to obtain
   three additive summands, then deal them as Boolean RSS5 with threshold PRF keys.
3. Transpose into packed bit planes, reduce the three summands with
   `full_adder_reduce`, and obtain their sum's MSB with `binary_add_2_get_msb`.
4. Use `rss5_ops::open` to reconstruct the resulting Boolean words at all parties.

The MSB is the sign bit of the sum **modulo 2^16**; consumers must establish the
numeric bounds needed for their comparison. `binary_add_2_get_msb` expects the
full-adder layout, including a zero lowest bit in its second operand.

All parties must agree on batch sizes, protocol call order and PRF configuration
(`aes_rng_prf` selects AES instead of the default ChaCha8 backend). These are
passive-security primitives; opening does not authenticate replicated shares.
Callers must bound the entire operation with a deadline and discard the session
and its PRF state after errors or cancellation. The primitives do not perform
request agreement or install a service-level timeout themselves.

`ampc-actor-utils/tests/orbit5_protocol.rs` checks the complete chain against a
plaintext oracle, including repeated calls, rotated recipients, wrapping values
and packed-word boundaries. Run it with either backend:

```sh
cargo test --locked --release -p ampc-actor-utils --test orbit5_protocol
cargo test --locked --release -p ampc-actor-utils --features aes_rng_prf --test orbit5_protocol
```

## Releases

The [release workflow](.github/workflows/release.yml) uses release-plz to prepare
version and changelog pull requests on pushes to `main`. It can also be run
manually from `main`. Merging a release pull request creates GitHub releases and
tags named `<crate>-v<version>`, for example `ampc-server-utils-v0.1.0`.
All workspace members are managed independently; no crates are published to a
Cargo registry. Key Manager container images use the separate
[Build and Publish Key Manager workflow](.github/workflows/key-manager-build-and-push.yml).

In the repository's **Settings > Actions > General > Workflow permissions**, enable
**Allow GitHub Actions to create and approve pull requests**. The workflow uses
the built-in `GITHUB_TOKEN`; no registry credentials are needed.

CI does not run automatically on release pull requests created with `GITHUB_TOKEN`.
Before merging, push a commit to the release branch using a maintainer account
to trigger the checks. An empty commit is sufficient.

## License

Unless otherwise specified, all code in this repository is dual-licensed under
either:

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0, with LLVM Exceptions ([LICENSE-APACHE](LICENSE-APACHE))

at your option. This means you may select the license you prefer to use.

Any contribution intentionally submitted for inclusion in the work by you, as
defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
