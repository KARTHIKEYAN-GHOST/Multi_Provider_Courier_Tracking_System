"""Run the Demo Nova adapter worker: ``uv run python -m adapters.demonova``."""

from courier_adapter_sdk import run

from . import DemoNovaAdapter

if __name__ == "__main__":
    run(DemoNovaAdapter())
