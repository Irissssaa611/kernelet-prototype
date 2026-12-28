#!/bin/sh

# SPDX-License-Identifier: MPL-2.0
# Entrypoint for the benchmark VM

set -e

BENCHMARK_ROOT="/benchmark"
READY_MESSAGE="The VM is ready for the benchmark."

BENCHMARK_NAME=$1
SYSTEM="${2:-asterinas}"
echo "Running benchmark: ${BENCHMARK_NAME} on ${SYSTEM}"

print_help() {
    echo "Usage: $0 <benchmark_name> <system_type>"
    echo "  benchmark_name: The name of the benchmark to run."
    echo "  system_type: The type of system to run the benchmark on. 'linux' or 'asterinas'."
}

# Validate arguments
check_benchmark_name() {
    if [ -z "${BENCHMARK_NAME}" ] || [ -z "${SYSTEM}" ]; then
        echo "Error: Invalid arguments."
        print_help
        exit 1
    fi

    local full_path="${BENCHMARK_ROOT}/${BENCHMARK_NAME}"

    if ! [ -d "${full_path}" ]; then
        echo "Directory '${BENCHMARK_NAME}' does not exist in the benchmark directory."
        print_help
        exit 1
    fi
}

prepare_system() {
    if [ ! -d /tmp ]; then
        mkdir /tmp
    fi

    # System-specific preparation
    if [ "$SYSTEM" = "linux" ]; then
        # Mount necessary fs
        mount -t devtmpfs devtmpfs /dev
        mount -t proc proc /proc
        # Enable network
        ip link set lo up
        ip link set eth0 up
        ifconfig eth0 10.0.2.15
        case "$BENCHMARK_NAME" in
            fio/raw_*) ;; # The first disk is unformatted.
            *) mount -t ext2 /dev/vda /ext2 ;;
        esac
        case "$BENCHMARK_NAME" in
            fio/ext2_seq_read_bw|fio/ext2_seq_write_bw)
                # Keep the 1 GiB buffered fio file below both dirty limits.
                # Linux halves the background limit if the two limits are equal.
                echo 100 > /proc/sys/vm/dirty_ratio
                echo 99 > /proc/sys/vm/dirty_background_ratio
                ;;
        esac
    elif [ "$SYSTEM" = "asterinas" ]; then
        # Asterinas-specific preparation (if any)
        :
    else
        echo "Error: Unknown system type. Please set SYSTEM to 'linux' or 'asterinas'."
        exit 1
    fi
}

main() {
    # Check if the benchmark name is valid
    check_benchmark_name

    # Prepare the system
    prepare_system
    # A failed mount must never turn an ext2 result into an initramfs result.
    if grep -q /ext2 "${BENCHMARK_ROOT}/${BENCHMARK_NAME}/run.sh"; then
        grep ' /ext2 ext2 ' /proc/mounts || {
            echo "Missing ext2 benchmark volume" >&2
            exit 1
        }
    fi

    # Message to notify the host script. It must align with the READY_MESSAGE in host_guest_bench_runner.sh.
    # DO NOT REMOVE THIS LINE!!!
    echo "${READY_MESSAGE}"

    # Run the benchmark
    BENCHMARK_SCRIPT=${BENCHMARK_ROOT}/${BENCHMARK_NAME}/run.sh
    chmod +x ${BENCHMARK_SCRIPT}
    ${BENCHMARK_SCRIPT}
    echo "Benchmark finished: ${BENCHMARK_NAME} on ${SYSTEM}"

    # Shutdown explicitly if running on Linux
    if [ "$SYSTEM" = "linux" ]; then
        poweroff -f
    fi
}

main "$@"
