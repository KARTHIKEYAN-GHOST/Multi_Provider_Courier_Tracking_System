"""Run the Demo Shield Logistics adapter worker: ``uv run python -m adapters.demoshield``."""

from courier_adapter_sdk import run

from . import DemoShieldAdapter

if __name__ == "__main__":
    run(DemoShieldAdapter())
