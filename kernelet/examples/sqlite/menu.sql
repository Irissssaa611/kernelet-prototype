-- SPDX-License-Identifier: MPL-2.0
CREATE TABLE menu (
    drink TEXT PRIMARY KEY,
    price_cents INTEGER NOT NULL CHECK (price_cents >= 0)
);

INSERT INTO menu VALUES
    ('Espresso', 250),
    ('Cappuccino', 400),
    ('Iced matcha', 450);
