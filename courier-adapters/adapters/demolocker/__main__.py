"""Run the Demo Locker Logistics adapter worker: ``uv run python -m adapters.demolocker``."""

from courier_adapter_sdk import run

from . import DemoLockerAdapter

if __name__ == "__main__":
    run(DemoLockerAdapter())
