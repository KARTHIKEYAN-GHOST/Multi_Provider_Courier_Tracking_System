"""Run the Demo Trans adapter worker: ``uv run python -m adapters.demotrans``."""

from courier_adapter_sdk import run

from . import DemoTransAdapter

if __name__ == "__main__":
    run(DemoTransAdapter())
