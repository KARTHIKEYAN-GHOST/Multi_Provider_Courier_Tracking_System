"""Run the Demo Vault Logistics adapter worker: ``uv run python -m adapters.demovault``."""

from courier_adapter_sdk import run

from . import DemoVaultAdapter

if __name__ == "__main__":
    run(DemoVaultAdapter())
