## [0.4.0](https://github.com/onive/ocr-tool/releases/tag/v0.4.0)

Подпапки для каждой папки отдельно в GUI-списке и более чистая шапка.

**Что нового**

- **Подпапки для каждой папки.** У каждой папки в списке документов появился свой переключатель «Подпапки»: в одном задании часть папок можно обходить рекурсивно, а часть — только на один уровень. Новая папка берёт значение из чекбокса «Обходить вложенные папки» в окне «Дополнительно»; чекбокс теперь задаёт только значение по умолчанию и не меняет уже добавленные папки. Поведение CLI `--recursive` не изменилось.
- **Шапка GUI.** Подзаголовок больше не повторяет «локально»: «РАСПОЗНАВАНИЕ ДОКУМЕНТОВ · БЕЗ ОБЛАКА». Бейдж LOCAL/ЛОКАЛЬНО и номер версии остались.

**Установка**

- Windows: скачать `ocr-tool-0.4.0-windows-x64.zip`, распаковать, запустить `ocr-tool-gui.exe`.
- Linux/macOS: скачать `ocr-tool-0.4.0-linux-x64.tar.gz` или `ocr-tool-0.4.0-macos-arm64.tar.gz`, распаковать, запустить `ocr-tool-gui`.
- Модель (~3.4 ГБ) скачивается по кнопке **СКАЧАТЬ МОДЕЛЬ** при первом запуске; runtime/PDFium уже в архиве.
- **Контрольные суммы.** В релизе опубликованы общий `SHA256SUMS` и `.sha256` sidecar для каждого архива.
- **Linux:** `sha256sum -c SHA256SUMS`; sidecar — `sha256sum -c <архив>.sha256`.
- **macOS:** `shasum -a 256 -c SHA256SUMS`; sidecar — `shasum -a 256 -c <архив>.sha256`.
- **Windows:** `(Get-FileHash <файл> -Algorithm SHA256).Hash` и сравните со строкой в `SHA256SUMS`; подробнее — `docs/verification.md`.
- Аттестации: `gh attestation verify <файл> -R onive/ocr-tool` — build provenance для архивов этого релиза.
- Архивы **unsigned** (секреты Authenticode/Developer ID не заданы); SHA256/attestation не убирают предупреждения SmartScreen/Gatekeeper.

Подробности — в [CHANGELOG.md](https://github.com/onive/ocr-tool/blob/v0.4.0/CHANGELOG.md).
