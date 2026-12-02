# Run a Redis leaderboard

Keep score for a penguin race in a private Redis server. The server and client communicate through a Unix socket inside the guest.

From `kernelet/` in the [development container](../../book/src/runkl/developer-guide.md#quick-start), start the guest.

```sh
make run-runkl DOCKERFILE=./examples/redis/Dockerfile
```

At `redis#`, start the server and open its client.

```sh
redis-server /etc/redis/leaderboard.conf
redis-cli -s /tmp/redis.sock
```

Enter the racers, then give Pip a boost and see who takes the lead.

```text
ZADD race 12 Pip 18 Waddle 15 Pebble
ZREVRANGE race 0 -1 WITHSCORES
ZINCRBY race 10 Pip
ZREVRANGE race 0 -1 WITHSCORES
```

Type `QUIT` to leave the client, then `exit` to leave the guest.
