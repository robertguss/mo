# Contributing

Thanks for your interest in Mo.

Mo v0.9.5 is the Gate 2 release candidate. Use [GitHub Issues](https://github.com/robertguss/mo/issues)
for bugs and feedback. Include the output of `mo --version`, your operating system,
and a small program or command that reproduces the behavior.

External pull requests are paused while the language and runtime stabilize.

If you are building locally to explore the toolchain:

```sh
cargo build --release --bin mo
bash ci/check.sh rust
```

This file will expand with full contribution guidelines once Mo opens for external pull requests.
