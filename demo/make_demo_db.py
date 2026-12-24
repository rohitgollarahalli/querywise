#!/usr/bin/env python3
"""Create demo.db, a small SQLite file with obviously fake data (stdlib only)."""
import os
import sqlite3

HERE = os.path.dirname(os.path.abspath(__file__))
PATH = os.path.join(HERE, "demo.db")

USERS = [
    (1, "Ada Example", "ada@example.com", "000-12-0001", "2024-01-05"),
    (2, "Grace Sample", "grace@example.com", "000-12-0002", "2024-01-19"),
    (3, "Linus Test", "linus@example.com", "000-12-0003", "2024-02-02"),
    (4, "Margaret Demo", "margaret@example.com", "000-12-0004", "2024-02-14"),
    (5, "Dennis Mock", "dennis@example.com", "000-12-0005", "2024-03-01"),
]
ORDERS = [
    (1, 1, "Keyboard", 79.00, "2024-02-01"),
    (2, 1, "Monitor", 249.00, "2024-02-11"),
    (3, 2, "USB hub", 24.50, "2024-02-20"),
    (4, 3, "Laptop stand", 39.90, "2024-03-02"),
    (5, 3, "Webcam", 59.00, "2024-03-09"),
    (6, 3, "Headset", 89.00, "2024-03-15"),
    (7, 5, "Desk mat", 19.99, "2024-03-22"),
]

if os.path.exists(PATH):
    os.remove(PATH)
db = sqlite3.connect(PATH)
db.executescript(
    """
    CREATE TABLE users (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        email TEXT NOT NULL,
        ssn TEXT NOT NULL,
        signed_up TEXT NOT NULL
    );
    CREATE TABLE orders (
        id INTEGER PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES users(id),
        item TEXT NOT NULL,
        total REAL NOT NULL,
        ordered_on TEXT NOT NULL
    );
    """
)
db.executemany("INSERT INTO users VALUES (?,?,?,?,?)", USERS)
db.executemany("INSERT INTO orders VALUES (?,?,?,?,?)", ORDERS)
db.commit()
db.close()
print("wrote", PATH)
