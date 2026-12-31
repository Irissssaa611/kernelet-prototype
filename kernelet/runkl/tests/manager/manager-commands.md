# Offline manager test commands

The manager acceptance test runs these commands as root in the prepared Linux VM.

```sh
image=docker.io/library/alpine:3.22.8
```

## Docker Engine

### Import image

```sh
docker load -i /opt/runkl/images/alpine-3.22.8.tar
```

### Run one command

```sh
docker run --name runkl-docker-demo --runtime=runkl --network=none "$image" /bin/cat /etc/alpine-release
```

### Open a shell

```sh
docker run --name runkl-docker-shell -it --runtime=runkl --network=none "$image" /bin/sh
```

### Inspect

```sh
docker ps -a
```

### Clean up

```sh
docker rm runkl-docker-demo runkl-docker-shell
```

## Run Alpine with Podman

### Import image

```sh
podman load -i /opt/runkl/images/alpine-3.22.8.tar
```

### Run one command

```sh
podman run --name runkl-podman-demo --security-opt=no-new-privileges "$image" cat /etc/alpine-release
```

### Open a shell

```sh
podman run --name runkl-podman-shell -it --security-opt=no-new-privileges "$image" /bin/sh
```

### Inspect

```sh
podman ps -a
```

### Clean up

```sh
podman rm runkl-podman-demo runkl-podman-shell
```

## Run Alpine with containerd

### Import image

```sh
ctr images import --snapshotter=native /opt/runkl/images/alpine-3.22.8.tar
mkdir -p /mnt/runkl-alpine
ctr images mount --snapshotter=native "$image" /mnt/runkl-alpine
mkdir -p /var/lib/runkl-workloads
mkdir -m700 /var/lib/runkl-workloads/runkl-demo /var/lib/runkl-workloads/runkl-shell
```

### Run one command

```sh
cat > /run/runkl-alpine.json <<'JSON'
{
  "ociVersion": "1.1.0",
  "annotations": { "org.asterinas.runkl.snapshot": "managed" },
  "root": { "path": "/mnt/runkl-alpine" },
  "process": {
    "cwd": "/",
    "user": { "uid": 0, "gid": 0 },
    "env": ["PATH=/usr/bin:/bin"],
    "args": ["/bin/sh", "-c", "cat /etc/alpine-release && exit 7"]
  },
  "linux": { "namespaces": [{"type": "uts"}, {"type": "ipc"}, {"type": "mount"}] }
}
JSON
status=0
ctr run --runtime=io.containerd.runkl.v2 --config /run/runkl-alpine.json runkl-demo || status=$?
echo "guest exit status: $status"
```

### Open a shell

```sh
sed 's|"args": .*|"terminal": true, "args": ["/bin/sh"]|' \
    /run/runkl-alpine.json > /run/runkl-shell.json
ctr run --tty --runtime=io.containerd.runkl.v2 --config /run/runkl-shell.json runkl-shell
```

### Inspect

```sh
ctr containers list
ctr tasks list
```

### Clean up

```sh
ctr containers rm runkl-demo runkl-shell
for id in runkl-demo runkl-shell; do
    rm -f "/var/lib/runkl-workloads/$id/runkl-root.ext2"
    rmdir "/var/lib/runkl-workloads/$id"
done
ctr images unmount /mnt/runkl-alpine
rmdir /mnt/runkl-alpine
rm /run/runkl-alpine.json /run/runkl-shell.json
```
