## [0.2.0](https://github.com/onive/ocr-tool/releases/tag/v0.2.0)

Вставка изображений из буфера обмена в GUI; остальной OCR-функционал без изменений.

**Что нового**

- **Вставка из буфера**: `Ctrl+V` или кнопка **ВСТАВИТЬ** добавляет изображение из системного буфера обмена. Оно сохраняется как временный PNG и работает как обычный входной файл — с теми же форматами вывода, профилями и извлечением блоков.

**Установка**

- Windows: скачать `ocr-tool-0.2.0-windows-x64.zip`, распаковать, запустить `ocr-tool-gui.exe`.
- Linux/macOS: скачать `ocr-tool-0.2.0-linux-x64.tar.gz` или `ocr-tool-0.2.0-macos-arm64.tar.gz`, распаковать, запустить `ocr-tool-gui`.
- Модель скачивается при первом запуске (~3.4 ГБ); runtime/PDFium уже в архиве.
- Контрольные суммы: в этом релизе опубликованы общий `SHA256SUMS` и `.sha256` sidecar для каждого архива; проверка — `sha256sum -c SHA256SUMS` (Linux/macOS) или `certutil -hashfile <файл> SHA256` (Windows).
- Аттестации: `gh attestation verify <файл> -R onive/ocr-tool` — build provenance для архивов этого релиза.
- Архивы **unsigned** (секреты Authenticode/Developer ID не заданы); SHA256/attestation не убирают предупреждения SmartScreen/Gatekeeper.

Подробности — в [CHANGELOG.md](https://github.com/onive/ocr-tool/blob/master/CHANGELOG.md).
