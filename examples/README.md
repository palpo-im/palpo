# Host-based bridge setup

Use these steps with [DingTalk](with-dingtalk/README.md),
[Discord](with-discord/README.md) or [Feishu](with-feishu/README.md).
[Telegram](with-telegram/README.md) runs Palpo and PostgreSQL inside Compose
and has its own setup.

1. From the repository root, enter the directory for your bridge. The example
   below uses Discord. These Compose files use host networking, so the bridge
   can reach the Palpo process at `http://127.0.0.1:6006`. Run one example at
   a time.

   ```bash
   cd examples/with-discord
   mkdir -p data
   test -e data/config.yaml || cp config.example.yaml data/config.yaml
   ```

2. Create a dedicated PostgreSQL database for Palpo. In the shell that will
   start Palpo, set `PALPO_DB__URL` to its connection URL, for example
   `postgres://postgres:<password>@localhost:5432/palpo_local`. The bridge
   may need its own database. See its `data/config.yaml` settings.
3. Generate two independent tokens with `openssl rand -hex 32` and set
   `as_token` and `hs_token` in both the registration YAML under
   `appservices/` and the bridge's `data/config.yaml`. Discord places these
   keys under `bridge`. DingTalk and Feishu use `appservice`. Keep the
   edited registration file private and out of your commits.
4. Return to step 2 of your bridge's guide and configure the provider.
   Run Compose and Cargo commands from this same example directory so Palpo
   finds the relative `appservices/` directory. Check the homeserver with
   `curl -f http://127.0.0.1:6006/healthz`.
