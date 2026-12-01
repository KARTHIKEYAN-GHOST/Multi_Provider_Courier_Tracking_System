"""Run the Demo Freight adapter worker: ``uv run python -m adapters.demofreight``."""

from courier_adapter_sdk import run

from . import DemoFreightAdapter

if __name__ == "__main__":
    run(DemoFreightAdapter())
