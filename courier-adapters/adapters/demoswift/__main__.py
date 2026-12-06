"""Run the Demo Swift adapter worker: ``uv run python -m adapters.demoswift``."""

from courier_adapter_sdk import run

from . import DemoSwiftAdapter

if __name__ == "__main__":
    run(DemoSwiftAdapter())
