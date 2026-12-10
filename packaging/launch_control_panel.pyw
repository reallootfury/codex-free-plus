"""Console-free desktop entry point when Python's .pyw association exists."""
import sys

sys.dont_write_bytecode = True

from control_panel import main

if __name__ == "__main__":
    main()
