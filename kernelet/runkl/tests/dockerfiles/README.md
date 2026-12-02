# runkl workload examples

Each directory contains a small test workload for runkl, including its Dockerfile and local build inputs. Use that directory as the build context so that `COPY` paths resolve inside the workload. The examples target `linux/amd64`. The development image fetches Alpine by digest and gives each new manager VM its `alpine:3.22.8` base. All four Dockerfiles build offline in that VM.

| Workload | Expected behavior |
|---|---|
| [hello](hello/Dockerfile) | Runs the [bundled script](hello/hello.sh) and prints `hello \| v1 \| cwd=/app \| argc=1 \| arg=from image`. |
| [shell](shell/Dockerfile) | Starts an Alpine shell. With a terminal attached, enter `cat /etc/alpine-release` to print the version, then `exit`. |
| [exit-status](exit-status/Dockerfile) | Prints `exiting with status 7` to standard error and exits with status 7. |
| [multi-stage](multi-stage/Dockerfile) | Copies a file from the build stage into the final image and prints its contents, `release`. |

To add a workload, create a sibling directory containing its Dockerfile and any files it copies, then add its expected output or exit behavior to the table.
