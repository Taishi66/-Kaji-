# Building and Running kaji with Docker

This guide covers building a Docker image for the kaji CLI from this repository
and running it. kaji publishes no prebuilt images; build the image locally.

## Building the Image

### Prerequisites

- Docker 20.10 or later
- Docker Buildx (for multi-platform builds)
- A checkout of this repository

### Build

From the repository root:

```bash
docker build -t kaji:local .
```

The root `Dockerfile`:
- Uses a multi-stage build: a Rust build stage and a Debian Bookworm slim runtime stage
- Builds `kaji-cli` in release mode with LTO, `opt-level = "z"` and stripping
- Copies the `kaji` binary to `/usr/local/bin/kaji` in the runtime image

For multi-platform builds:
```bash
docker buildx build --platform linux/amd64,linux/arm64 -t kaji:multi .
```

## Running kaji in Docker

### CLI Mode

Basic usage:
```bash
# Show help
docker run --rm kaji:local --help

# Run a command
docker run --rm \
  -e KAJI_PROVIDER=openai \
  -e KAJI_MODEL=gpt-4o \
  -e OPENAI_API_KEY=$OPENAI_API_KEY \
  kaji:local run -t "Explain Docker containers"
```

With volume mounts for file access:
```bash
docker run --rm \
  -v $(pwd):/workspace \
  -w /workspace \
  -e KAJI_PROVIDER=openai \
  -e KAJI_MODEL=gpt-4o \
  -e OPENAI_API_KEY=$OPENAI_API_KEY \
  kaji:local run -t "Analyze the code in this directory"
```

Interactive session:
```bash
docker run -it --rm \
  -e KAJI_PROVIDER=openai \
  -e KAJI_MODEL=gpt-4o \
  -e OPENAI_API_KEY=$OPENAI_API_KEY \
  kaji:local session
```

### Docker Compose

Build the image first (`docker build -t kaji:local .`), then create a
`docker-compose.yml`:

```yaml
services:
  kaji:
    image: kaji:local
    environment:
      - KAJI_PROVIDER=${KAJI_PROVIDER:-openai}
      - KAJI_MODEL=${KAJI_MODEL:-gpt-4o}
      - OPENAI_API_KEY=${OPENAI_API_KEY}
    volumes:
      - ./workspace:/workspace
      - kaji-config:/home/kaji/.config/kaji
    working_dir: /workspace
    stdin_open: true
    tty: true

volumes:
  kaji-config:
```

Run with:
```bash
docker compose run --rm kaji session
```

## Configuration

### Environment Variables

The image accepts the standard kaji environment variables:

- `KAJI_PROVIDER`: LLM provider id (for example `openai` or `anthropic`)
- `KAJI_MODEL`: model id
- Provider-specific API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc.)

### Persistent Configuration

Mount the configuration directory to persist settings:
```bash
docker run --rm -it \
  -v ~/.config/kaji:/home/kaji/.config/kaji \
  kaji:local configure
```

### Installing Additional Tools

The image runs as the non-root user `kaji` by default. To install additional
packages, run as root:

```bash
docker run --rm \
  -u root \
  --entrypoint bash \
  kaji:local \
  -c "apt-get update && apt-get install -y vim && kaji --version"
```

Or extend the image with your own Dockerfile:

```dockerfile
FROM kaji:local
USER root
RUN apt-get update && apt-get install -y \
    vim \
    tmux \
    && rm -rf /var/lib/apt/lists/*
USER kaji
```

## Image Details

- **Base image**: Debian Bookworm slim
- **Binary**: `/usr/local/bin/kaji`
- **User**: non-root `kaji` (UID 1000), home `/home/kaji`, config directory
  `/home/kaji/.config/kaji`
- **Runtime packages**: `ca-certificates`, `libssl3`, `libdbus-1-3`, `libgomp1`,
  `libxcb1`, `curl`, `git`

## Troubleshooting

### Permission Issues

If you encounter permission errors when mounting volumes:
```bash
docker run --rm \
  -v $(pwd):/workspace \
  -w /workspace \
  -u $(id -u):$(id -g) \
  kaji:local run -t "List files"
```

### API Key Issues

If API keys aren't being recognized:
1. Ensure environment variables are set in the shell that runs `docker`
2. Check that quotes are handled correctly in your shell
3. Use `docker run --env-file .env` for multiple environment variables

### Network Issues

For accessing local services from within the container:
```bash
docker run --rm --network host kaji:local
```

## Advanced Usage

### Custom Entrypoint

Override the default entrypoint for debugging:
```bash
docker run --rm -it --entrypoint bash kaji:local
```

### Resource Limits

Set memory and CPU limits:
```bash
docker run --rm \
  --memory="2g" \
  --cpus="2" \
  kaji:local
```

## Related Documentation

- [README.md](README.md) - native install with `./install.sh`
- [BUILDING_LINUX.md](BUILDING_LINUX.md) - building on Linux
