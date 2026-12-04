#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

is_termux() {
  [ -n "${TERMUX_VERSION:-}" ] || [ "$(uname -o 2>/dev/null || true)" = "Android" ]
}

setup_termux_env() {
  if ! is_termux; then
    return 0
  fi

  if command -v pkg >/dev/null 2>&1; then
    local pkgs=()
    if ! command -v cargo >/dev/null 2>&1; then
      pkgs+=("rust")
    fi
    if ! command -v node >/dev/null 2>&1; then
      pkgs+=("nodejs-lts")
    fi
    for cmd in clang make pkg-config; do
      if ! command -v "$cmd" >/dev/null 2>&1; then
        pkgs+=("$cmd")
      fi
    done

    if [ "${#pkgs[@]}" -gt 0 ]; then
      echo "[info] Preparando ferramentas Termux (${pkgs[*]})..."
      pkg update -y >/dev/null 2>&1 || true
      pkg install -y "${pkgs[@]}"
    fi
  fi
}

setup_termux_env

# Carrega .env se existir, senão cria a partir do .env.example
if [ ! -f ".env" ]; then
  if [ -f ".env.example" ]; then
    cp .env.example .env
    RANDOM_SECRET=""
    if command -v openssl >/dev/null 2>&1; then
      RANDOM_SECRET=$(openssl rand -hex 48)
    elif command -v node >/dev/null 2>&1; then
      RANDOM_SECRET=$(node -e "console.log(require('crypto').randomBytes(48).toString('hex'))")
    elif [ -r /dev/urandom ]; then
      RANDOM_SECRET=$(od -An -tx1 -N48 /dev/urandom | tr -d ' \n')
    fi
    if [ -n "$RANDOM_SECRET" ]; then
      sed -i "s|JWT_SECRET=.*|JWT_SECRET=${RANDOM_SECRET}|" .env
    fi
    chmod 600 .env
    echo "[info] Arquivo .env criado automaticamente a partir de .env.example."
  else
    echo "[erro] Arquivo .env e .env.example não encontrados."
    exit 1
  fi
fi

# Lê PORT padrão do .env caso não seja passada como argumento
DEFAULT_PORT=$(grep -E '^PORT=' .env | tail -n 1 | cut -d '=' -f2- | tr -d '[:space:]' || true)
DEFAULT_PORT=${DEFAULT_PORT:-8080}

PORT_ARG="${1:-$DEFAULT_PORT}"
FORCE_BUILD="${2:-}"

if ! [[ "$PORT_ARG" =~ ^[0-9]+$ ]] || [ "$PORT_ARG" -lt 1 ] || [ "$PORT_ARG" -gt 65535 ]; then
  echo "[erro] Porta inválida: '$PORT_ARG'. Informe um número entre 1 e 65535."
  echo "Exemplo de uso: ./iniciar.sh 8080"
  exit 1
fi

BACKEND_BIN="backend/target/release/confeitaria-backend"

needs_rust_build() {
  [ "$FORCE_BUILD" = "--build" ] && return 0
  [ ! -x "$BACKEND_BIN" ] && return 0
  [ "backend/Cargo.toml" -nt "$BACKEND_BIN" ] && return 0
  if find backend/src -type f -newer "$BACKEND_BIN" -print -quit 2>/dev/null | grep -q .; then
    return 0
  fi
  return 1
}

if needs_rust_build; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "[erro] Rust/Cargo não encontrado. Instale via https://rustup.rs para compilar o backend."
    exit 1
  fi
  echo "[info] Compilando backend Rust (modo release otimizado)..."
  cargo build --release --manifest-path backend/Cargo.toml
fi

needs_npm_install() {
  local dir="$1"
  [ ! -d "$dir/node_modules" ] && return 0
  [ ! -f "$dir/node_modules/.package-lock.json" ] && return 0
  [ "$dir/package.json" -nt "$dir/node_modules/.package-lock.json" ] && return 0
  [ -f "$dir/package-lock.json" ] && [ "$dir/package-lock.json" -nt "$dir/node_modules/.package-lock.json" ] && return 0
  return 1
}

if [ ! -f "frontend/dist/index.html" ] || [ "$FORCE_BUILD" = "--build" ]; then
  if ! command -v npm >/dev/null 2>&1; then
    echo "[erro] Node.js/npm não encontrado para compilar a interface Web."
    exit 1
  fi
  # Garante uso de rollup/esbuild em WASM (evita Segmentation fault no Termux/Android)
  if needs_npm_install "frontend" || compgen -G "frontend/node_modules/@rollup/rollup-*" >/dev/null || [ -d "frontend/node_modules/@esbuild" ]; then
    echo "[info] Instalando dependências do frontend..."
    rm -rf frontend/node_modules/@rollup/rollup-* frontend/node_modules/@esbuild
    npm install --prefix frontend
  fi
  echo "[info] Compilando interface Web..."
  npm run build --prefix frontend
fi

echo "[info] Iniciando servidor Rust na porta ${PORT_ARG}..."
exec "./${BACKEND_BIN}" "$PORT_ARG"
