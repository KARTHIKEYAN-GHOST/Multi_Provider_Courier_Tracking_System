"""Run the demo desk worker: ``uv run python -m adapters.demo_desk``."""

from courier_adapter_sdk import run

from . import DemoDeskAdapter

if __name__ == "__main__":
    run(DemoDeskAdapter())
