"""Check the shipped Compose models offline. No daemon, pull or build required."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]
DEPLOY = ROOT / "deploy/docker"
EXAMPLES = ROOT / "examples"


def compose(directory, *files):
    flags = [item for file in files for item in ("-f", file)]
    env = dict(os.environ, PALPO_POSTGRES_PASSWORD="fixture", PALPO_HOST="matrix.example.test",
               ACME_EMAIL="admin@example.test", COMPOSE_DISABLE_ENV_FILE="1")
    env.pop("COMPOSE_FILE", None)
    result = subprocess.run(
        ["docker", "compose", *flags, "config", "--format", "json"],
        cwd=directory, env=env, check=True, stdout=subprocess.PIPE, timeout=60,
    )
    return json.loads(result.stdout)


class DeploymentTests(unittest.TestCase):
    def test_server_image(self):
        dockerfile = (ROOT / "build/docker/Dockerfile.palpo").read_text()
        self.assertIn("cargo build --locked --release -p palpo --bin palpo", dockerfile)
        self.assertIn("mkdir -p /var/palpo/space", dockerfile)
        self.assertIn("http://localhost:8008/healthz", dockerfile)

    def test_bridge_examples(self):
        for name in ("dingtalk", "discord", "feishu"):
            with self.subTest(name=name):
                directory = EXAMPLES / f"with-{name}"
                config = tomllib.loads((directory / "palpo.toml").read_text())
                registrations = directory / config["appservice_registration_dir"]
                self.assertTrue((registrations / f"{name}-registration.yaml").is_file())
                self.assertTrue((directory / "config.example.yaml").is_file())
                self.assertIn("cargo run -p palpo --bin palpo -- -c palpo.toml",
                              (directory / "README.md").read_text(encoding="utf-8"))

    def check_storage(self, directory, model):
        config = tomllib.loads((directory / "palpo.toml").read_text())
        self.assertEqual(config["listeners"][0]["address"], "0.0.0.0:8008")
        self.assertEqual(config["storage"], {"backend": "fs", "root": "/var/palpo/space"})
        kdl = (directory / "palpo.kdl").read_text(encoding="utf-8")
        self.assertIn('address="0.0.0.0:8008"', kdl)
        self.assertIn('root "/var/palpo/space"', kdl)
        service = model["services"]["palpo"]
        self.assertEqual(service["depends_on"]["postgres"]["condition"], "service_healthy")
        postgres = model["services"]["postgres"]
        self.assertNotIn("ports", postgres)
        self.assertEqual(set(postgres["networks"]), {"internal"})
        db = postgres["environment"]
        self.assertEqual(db["POSTGRES_PASSWORD"], "fixture")
        self.assertEqual(service["environment"]["PALPO_DB__URL"],
                         f"postgres://{db['POSTGRES_USER']}:fixture@postgres:5432/{db['POSTGRES_DB']}")
        self.assertIn("internal", service["networks"])
        self.assertIn("/var/lib/postgresql", [mount["target"] for mount in postgres["volumes"]])
        mounts = {mount["target"]: mount for mount in service["volumes"]}
        storage = mounts[config["storage"]["root"]]
        self.assertEqual(storage["type"], "volume")
        self.assertIn(storage["source"], model["volumes"])
        self.assertFalse(storage.get("read_only", False))
        self.assertTrue(mounts[service["environment"]["PALPO_CONFIG"]]["read_only"])

    @unittest.skipUnless(shutil.which("docker"), "needs Docker Compose")
    def test_proxy_overlays(self):
        local = compose(DEPLOY)
        self.check_storage(DEPLOY, local)
        port, = local["services"]["palpo"]["ports"]
        self.assertEqual((port["host_ip"], port["published"], port["target"]),
                         ("127.0.0.1", "8008", 8008))
        for overlay, network in (("with-caddy", "ingress"), ("with-traefik", "proxy"),
                                 ("for-traefik", "traefik")):
            with self.subTest(overlay=overlay):
                model = compose(DEPLOY, "compose.yml", f"compose.{overlay}.yml")
                self.check_storage(DEPLOY, model)
                self.assertEqual(model["services"]["postgres"], local["services"]["postgres"])
                palpo = model["services"]["palpo"]
                self.assertNotIn("ports", palpo)
                self.assertIn(network, palpo["networks"])
                if overlay == "for-traefik":
                    port = palpo["labels"]["traefik.http.services.palpo.loadbalancer.server.port"]
                    self.assertEqual(port, "8008")
                    self.assertTrue(model["networks"][network]["external"])
                    self.assertEqual(palpo["labels"]["traefik.docker.network"], network)
                else:
                    proxy = model["services"][overlay.removeprefix("with-")]
                    self.assertIn(network, proxy["networks"])
                    self.assertIn("palpo:8008", json.dumps(model["configs"]))
                    self.assertIn("matrix.example.test", json.dumps(model["configs"]))
                    if overlay == "with-traefik":
                        self.assertIn("certResolver: letsencrypt", model["configs"]["dynamic.yml"]["content"])
                        email = proxy["environment"]["TRAEFIK_CERTIFICATESRESOLVERS_LETSENCRYPT_ACME_EMAIL"]
                        self.assertEqual(email, "admin@example.test")

    @unittest.skipUnless(shutil.which("docker"), "needs Docker Compose")
    def test_telegram(self):
        directory = EXAMPLES / "with-telegram"
        model = compose(directory)
        self.check_storage(directory, model)
        port, = model["services"]["palpo"]["ports"]
        self.assertEqual((port["host_ip"], port["published"], port["target"]),
                         ("127.0.0.1", "6006", 8008))
        bridge = model["services"]["mautrix-telegram"]
        self.assertNotIn("ports", bridge)
        self.assertIn("internal", bridge["networks"])
        registration = directory / "appservices/telegram-registration.yaml"
        self.assertIn("http://mautrix-telegram:29317", registration.read_text(encoding="utf-8"))
        self.assertIn("http://palpo:8008", (directory / "README.md").read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
