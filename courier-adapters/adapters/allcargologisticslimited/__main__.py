"""Runs the allcargologisticslimited adapter's worker: ``python -m adapters.allcargologisticslimited``."""

from courier_adapter_sdk import run

from .adapter import AllcargoLogisticsAdapter

if __name__ == "__main__":
    run(AllcargoLogisticsAdapter())
