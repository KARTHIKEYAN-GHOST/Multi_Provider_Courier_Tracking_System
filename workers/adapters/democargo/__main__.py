"""Run the Demo Cargo adapter worker: ``uv run python -m adapters.democargo``."""

from courier_adapter_sdk import run

from . import DemoCargoAdapter

if __name__ == "__main__":
    run(DemoCargoAdapter())
