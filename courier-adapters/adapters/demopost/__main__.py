"""Run the Demo Post adapter worker: ``uv run python -m adapters.demopost``."""

from courier_adapter_sdk import run

from . import DemoPostAdapter

if __name__ == "__main__":
    run(DemoPostAdapter())
