# Kestrel

Kestrel is Hawk²’s small terminal client for assignments and personal tasks. It uses the generated LMSpec gRPC clients to talk to [Corvus](https://github.com/hawk-2/Corvus) over loopback. Corvus handles provider authentication and all Blackbaud communication.

## Run

Install Rust and the Buf CLI. Start Corvus in another terminal, then run Kestrel from this repository.

```sh
cargo run --locked
```

The default endpoint is `http://127.0.0.1:50051`. Set `KESTREL_ENDPOINT` for a different HTTP loopback address. With Corvus’s Hunter profile, provide the same local `CORVUS_GRPC_TOKEN` in Kestrel’s process environment. Kestrel does not read Hunter credentials.

| Key | Action |
|---|---|
| Up/Down or `k`/`j` | Move selection or scroll assignment details |
| Enter | Open assignment details or save a task form |
| Tab | Switch between lists or change form fields |
| `1` / `2` / `3` | Set your assignment progress to not started, in progress, or completed in the detail view |
| `n` / `e` / `d` | Create, edit, or delete a personal task |
| `r` | Refresh the lists |
| Esc | Return or cancel |
| `q` | Quit from a list or from assignment details |

Kestrel shows write controls according to Corvus’s capabilities and the selected record. Deadlines use the Corvus instance’s timezone. The app shows provider errors in the status area and retains its last data when a refresh fails.

[Hawk² documentation](https://hawk-2.github.io/docs/hawk-2/kestrel.html) · [MIT License](LICENSE)
