# Rust Uptime Monitor

Know when a website or server goes down, before the customers do. One small Rust program with a web dashboard, sign-in, alerts and a public status page.

![The uptime page](/docs/uptime.jpg)

## What it does

- Checks websites and ports on a schedule, as often as every 20 seconds.
- Can expect a certain status code or word on the page, and retries before calling it down.
- Keeps history with response times, and lists every outage with its length.
- Sends an alert when something goes down and when it is back: Slack, Discord or any JSON webhook.
- Has a public status page at `/status` that never shows addresses or error details. Turn it on in `client.toml`.

It is inspired by Uptime Kuma and written from scratch.

## Know the limits

- Checks run from the one place where this program runs, so a network problem there looks like an outage.
- Editors can check addresses inside your own network. They only see whether a check passed, but give the role only to people you trust.

## Run it on Windows

You need [Rust](https://rustup.rs) and nothing else. The first build downloads the right toolchain and takes a few minutes.

```powershell
cargo run --release
```

Open <http://127.0.0.1:8080> and create the admin account.

## Run it on Linux

The Linux build has not been tested yet. It needs a C compiler, `pkg-config` and the OpenSSL headers.

```sh
RUSTUP_TOOLCHAIN=stable cargo run --release
```

## Set it up for a client

1. Copy this repository.
2. Edit `client.toml`: name, colours, time zone, and which apps are on.
3. Replace `branding/logo.svg`.
4. Start it and create the admin account **before** the site is reachable from the internet. Until then, the first visitor could create it.
5. Put it behind a web server that provides HTTPS, pass on the original `Host` header, and set `secure_cookies = true`.

Back up the `data` folder while the program is stopped. It holds everything.

## Test it

```powershell
cargo test
```

The tests start the real server on a free port and use it like a browser would.

## More apps

This project is made from [rust-client-starter](https://github.com/txrunx/rust-client-starter), which has all apps together in one dashboard.
