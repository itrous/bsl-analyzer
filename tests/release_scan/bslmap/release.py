"""Получение выпуска: программа и исходники нужной версии. Токен GitHub не нужен."""

from __future__ import annotations

import hashlib
import http.client
import io
import os
import platform
import re
import shutil
import stat
import subprocess
import tarfile
import time
import urllib.error
import urllib.request
import zlib
from pathlib import Path

from .server import crashed

REPO = "https://github.com/itrous/bsl-analyzer"


class Unavailable(Exception):
    """Выпуск не получить: сеть, GitHub или нет файлов. Сама проверка при этом исправна."""


def fetch(url: str) -> bytes:
    """Скачать с тремя попытками: сеть раннера иногда подводит. 404 отдаётся как есть, остальное - Unavailable."""
    for attempt in range(3):
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "bsl-analyzer-map"}), timeout=180) as r:
                return r.read()
        except (OSError, http.client.HTTPException) as exc:
            if getattr(exc, "code", None) == 404:
                raise
            if attempt == 2:
                raise Unavailable(f"Не удалось скачать {url}: {exc}") from exc
            time.sleep(5)
    return b""


def vkey(v: str) -> tuple[int, ...]:
    return tuple(int(x) for x in re.findall(r"\d+", v)[:3])


def versions() -> list[str]:
    """Все метки vX.Y.Z по возрастанию."""
    text = fetch(f"{REPO}.git/info/refs?service=git-upload-pack").decode("utf-8", "replace")
    return sorted(set(re.findall(r"refs/tags/v(\d+\.\d+\.\d+)(?=[\n^])", text)), key=vkey)


def checksums(version: str) -> dict[str, str]:
    """{имя файла: SHA-256}. Пусто, если к метке не приложены программы."""
    try:
        text = fetch(f"{REPO}/releases/download/v{version}/checksums.txt").decode("utf-8", "replace")
    except urllib.error.HTTPError:  # 404
        return {}
    return {n: h for h, n in re.findall(r"^([0-9a-f]{64})\s+\*?(\S+)$", text, re.M)}


def published(below: str | None = None, same: bool = False) -> str:
    """Последний выпуск с готовыми программами; below - строго раньше этой версии.

    same: годится и сама эта версия. Номер сборки из develop совпадает с последним выпуском, с ним её и сравнивают."""
    for v in reversed([v for v in versions() if below is None or vkey(v) < vkey(below) or same and vkey(v) == vkey(below)][-12:]):
        if checksums(v):
            return v
        print(f"  у v{v} нет готовых программ, беру предыдущий выпуск")
    raise Unavailable("Не нашлось выпуска с готовыми программами.")


def asset() -> str:
    system = {"Windows": "windows", "Darwin": "darwin", "Linux": "linux"}.get(platform.system())
    arch = {"x86_64": "amd64", "amd64": "amd64", "arm64": "arm64", "aarch64": "arm64"}.get(platform.machine().lower())
    if not system or not arch:
        raise Unavailable(f"Для {platform.system()} {platform.machine()} нет готовой программы. Соберите bsl-analyzer-app сами и укажите --binary и --source.")
    return f"bsl-analyzer-app-{system}-{arch}" + (".exe" if system == "windows" else "")


def unpack(blob: bytes, dest: Path) -> None:
    """Распаковка с проверкой путей: архив не должен писать за пределы dest."""
    root = dest.resolve()
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as t:
        for m in t.getmembers():
            if not (dest / m.name).resolve().is_relative_to(root):
                raise Unavailable(f"Подозрительный путь в архиве: {m.name}")
            if m.isfile() or m.isdir():
                m.mode = 0o755 if m.isdir() else 0o644
                t.extract(m, dest)


def get(version: str, cache: Path) -> tuple[Path, Path]:
    """(программа, папка исходников) версии; второй раз берётся из cache, если это та же сверенная программа."""
    base = cache / f"v{version}"
    name = asset()
    binary, mark = base / name, base / f"{name}.sha256"
    if not (binary.is_file() and mark.is_file() and mark.read_bytes() == hashlib.sha256(binary.read_bytes()).hexdigest().encode()):
        want = checksums(version).get(name)
        if not want:
            raise Unavailable(f"К выпуску v{version} не приложен {name}. Выберите другую версию или соберите программу сами (--binary, --source).")
        url = f"{REPO}/releases/download/v{version}/{name}"
        print(f"  скачиваю {url}")
        data = fetch(url)
        if hashlib.sha256(data).hexdigest() != want:
            raise Unavailable(f"SHA-256 файла {name} не совпал с checksums.txt выпуска v{version}. Файл не сохранён.")
        base.mkdir(parents=True, exist_ok=True)
        binary.write_bytes(data)
        mark.write_text(want, encoding="utf-8")
        if os.name != "nt":
            binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    src = base / "src"
    if not (src / ".ok").is_file():
        url = REPO.replace("github.com", "codeload.github.com") + f"/tar.gz/refs/tags/v{version}"
        print(f"  скачиваю {url}")
        shutil.rmtree(src, ignore_errors=True)
        src.mkdir(parents=True)
        try:
            unpack(fetch(url), src)
        except (OSError, EOFError, tarfile.TarError, zlib.error) as exc:
            raise Unavailable(f"Не удалось получить {url}: {exc}") from exc
        (src / ".ok").write_text("ok", encoding="utf-8")
    source = next((p.parent for p in sorted(src.glob("*/Cargo.toml"))), None)
    if not source:
        raise Unavailable(f"В исходниках v{version} нет Cargo.toml. Удалите {base} и повторите.")
    return binary, source


def binary_version_info(binary: Path) -> tuple[str, bool]:
    """(строка версии или ошибки, упала/зависла ли команда --version)."""
    try:
        r = subprocess.run([str(binary), "--version"], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return f"программа не запускается: {exc}", True
    if r.returncode:
        return f"--version завершилась с кодом {r.returncode}: {(r.stderr or r.stdout).strip()[-300:]}", crashed(r.returncode)
    return (r.stdout or r.stderr).strip().replace("version ", ""), False


def binary_version(binary: Path) -> str:
    return binary_version_info(binary)[0]
