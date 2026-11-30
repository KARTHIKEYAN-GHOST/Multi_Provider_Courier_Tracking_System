"""Run the Demo Parcel adapter worker: ``uv run python -m adapters.demoparcel``."""

from courier_adapter_sdk import run

from . import DemoParcelAdapter

if __name__ == "__main__":
    run(DemoParcelAdapter())
