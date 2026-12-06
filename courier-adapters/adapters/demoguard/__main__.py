"""Run the Demo Guard adapter worker: ``uv run python -m adapters.demoguard``."""

from courier_adapter_sdk import run

from . import DemoGuardAdapter

if __name__ == "__main__":
    run(DemoGuardAdapter())
