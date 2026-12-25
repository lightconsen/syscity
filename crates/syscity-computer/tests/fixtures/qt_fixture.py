#!/usr/bin/env python3
"""Controlled Qt5 window used by the Linux multi-toolkit AT-SPI test."""

import argparse
import os
import sys

os.environ.setdefault("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
os.environ.setdefault("QT_ACCESSIBILITY", "1")

try:
    from PyQt6 import QtCore, QtGui, QtWidgets  # noqa: E402

    APP_EXEC = "exec"
except ImportError:
    from PyQt5 import QtCore, QtGui, QtWidgets  # noqa: E402

    APP_EXEC = "exec_"


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--state", required=True)
    return parser.parse_args()


def main():
    args = parse_args()
    with open(args.state, "w", encoding="utf-8"):
        pass

    def log(line):
        with open(args.state, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")
            handle.flush()

    app = QtWidgets.QApplication(sys.argv)
    app.setApplicationName("SyscityQtFixture")
    app.setApplicationDisplayName("SyscityQtFixture")
    log(
        "qt_env always_on="
        + str(os.environ.get("QT_LINUX_ACCESSIBILITY_ALWAYS_ON"))
        + " access="
        + str(os.environ.get("QT_ACCESSIBILITY"))
    )
    try:
        log(f"qt_accessibility_active={QtGui.QAccessible.isActive()}")
    except Exception as exc:
        log(f"qt_accessibility_probe_failed={exc}")

    window = QtWidgets.QWidget()
    window.setWindowTitle("Syscity Qt Fixture Target")
    window.resize(420, 220)
    layout = QtWidgets.QVBoxLayout(window)

    button = QtWidgets.QPushButton("Qt Press Me")
    button.setAccessibleName("Qt Press Me")
    count = {"value": 0}

    def press():
        count["value"] += 1
        log(f"qt_press count={count['value']}")

    button.clicked.connect(press)
    layout.addWidget(button)

    line = QtWidgets.QLineEdit("qt-seed")
    line.setAccessibleName("Qt Input Field")
    line.textChanged.connect(lambda text: log(f"qt_text={text}"))
    layout.addWidget(line)

    window.show()
    QtCore.QTimer.singleShot(0, lambda: log(f"ready pid={os.getpid()}"))
    sys.exit(getattr(app, APP_EXEC)())


if __name__ == "__main__":
    main()
