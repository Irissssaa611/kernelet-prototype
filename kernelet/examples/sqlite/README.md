# Run a café with SQLite

Open a café menu in SQLite and add a drink of your own. Each new guest starts with a fresh copy of the menu.

From `kernelet/` in the [development container](../../book/src/runkl/developer-guide.md#quick-start), start the guest.

```sh
make run-runkl DOCKERFILE=./examples/sqlite/Dockerfile
```

At `sqlite#`, open the café database.

```sh
sqlite3 -header -column cafe.db
```

At `sqlite>`, browse the menu, then add a drink and see what you can order for under four dollars.

```sql
SELECT * FROM menu ORDER BY price_cents;
INSERT INTO menu VALUES ('Penguin mocha', 375);
SELECT drink FROM menu WHERE price_cents < 400 ORDER BY price_cents;
```

Type `.quit` to return to the shell, then `exit` to leave the guest.
