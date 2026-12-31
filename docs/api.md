# Контракт HTTP API v1

Swagger UI и OpenAPI: /docs/ и /openapi.json. Тела JSON ограничены 32 КиБ. Ключ — x-api-key либо Bearer. Ошибки сервиса содержат code, message, retryable. Неизвестные/чужие UUID возвращают одинаковый 404. Стандартные ошибки формата HTTP-запроса могут возвращаться самим HTTP-фреймворком.

## Создание задачи

```json
{
  "url": "https://media.example.org/authorized.mp4",
  "format_ids": [],
  "output": "original",
  "audio_only": false,
  "transcode": false,
  "caption_ids": [],
  "include_thumbnail": false,
  "priority": 0
}
```

Правила:

- Обязателен только url. Ссылку и её query нельзя получить обратно через чтение статуса. Для прямых источников нужен домен из allowlist.
- Список format_ids пуст для автоматического выбора. Явно допускается один манифест или до двух обычных HTTP-дорожек. Если выбраны две дорожки, проверяется, что они дают разные аудио/видео. YouTube сравнивает готовый progressive-поток с допустимыми парами по качеству и размеру.
- output: original, mp4, mkv, webm, m4a, mp3. original с двумя дорожками выбирает MKV, а в режиме audio_only проверяет потоки и выдаёт MKA без перекодирования; transcode=true требует явный output. Форматы MP3/M4A подразумевают аудио.
- `max_output_bytes` необязателен: от 1024 байт до 1 TiB, не может поднять серверный предел. Эффективный лимит применяется к сумме медиа-входов и итоговому медиафайлу, не к субтитрам/обложкам. Если поле отсутствует, действует только общий `limits.max_artifact_bytes`. Telegram указывает собственный лимит на задачу; API и Next.js могут поле не отправлять.
- caption_ids — до 8 ID из /extract. include_thumbnail использует самую широкую доступную обложку. Дополнительные артефакты выдаются тем же endpoint.
- Приоритет от −10 до 10. Устаревшие задачи набирают вес, FIFO между равными.
- Idempotency-Key — 1–128 видимых ASCII-символов. Повтор совпадающего запроса возвращает 200 и исходную задачу; другой запрос под тем же ключом возвращает 409. Ключ действует до удаления истории задачи.
- Статусы queued, running, completed, failed, cancelled, expired. Отмена running подтверждает запрос; дождитесь cancelled. Завершившаяся до отмены задача возвращает 409.

Поле progress содержит phase, downloaded_bytes, total_bytes и processing_percent. Суммарный размер и процент обработки могут быть null. К повторным попыткам счётчик может уменьшиться; байты, оставшиеся на диске после возобновления, учитываются после проверки. Размеры файлов выдаются в artifacts.bytes. Времена — Unix epoch, миллисекунды UTC.

SSE требует заголовок ключа. Используйте fetch в доверенном клиенте, curl -N или прокси вашего сервера, а не ключ в query. Первое событие — snapshot, последующие progress и terminal; при переподключении получите текущий снимок, а не историю. Поток закрывается после terminal или при остановке сервера.

Файлы имеют Content-Disposition: attachment, Content-Length и Accept-Ranges: bytes. Поддерживаются открытые диапазоны и суффиксы; множественные или недопустимые диапазоны получают 416. Для скачивания используйте путь из id задачи и artifacts[].id, для локального имени — artifacts[].name. Истёкшие результаты недоступны, даже если очистка ещё не удалила их на диске.

## Webhooks

Администратор задаёт HTTPS-адрес отдельно для tenant в [webhooks] и домен в network.webhook_hosts. URL от пользователя API не принимается. Сервис отправляет JSON POST с event (job.completed, job.failed, job.cancelled), event_id (UUID задачи) и job. Код 2xx завершает доставку, 429/5xx или временная ошибка повторяются до пяти раз после первой попытки. Получатель должен дедуплицировать по event_id. Редиректы не исполняются. Не устанавливайте endpoint, доступ к которому не согласован с получателем. Подпись webhook по умолчанию не генерируется; настройте защищённый ingress и проверяемую конфигурацию получателя.

## Диагностика native YouTube в 0.2

Ниже правила встроенного extractor; для внешнего режима см. отдельный раздел External YouTube backend.

- `available` описывает наличие разрешённого адреса, не гарантирует скачивание.
  При SABR-only без обычных URL, cipher или HLS/DASH-манифеста возможны
  `media.unavailable_reason` и `formats[].unavailable_reason` со значением
  `sabr_only_protocol_not_supported`; последнее не заменяет причины DRM или
  требуемого преобразования подписи. На выборе неподдерживаемого SABR
  ошибка имеет `code=unsupported`, `retryable=false` и фиксированное поле
  `unsupported_reason=sabr_only_protocol_not_supported`. SABR-адрес никогда
  не публикуется, не помещается в список потоков и не запрашивается.
  При отсутствии доступного потока `media.unavailable_reason` также может иметь
  фиксированное значение `protected_stream` или `signature_transformation_required`.
  Это поле сохраняет приоритет DRM/подписи над SABR, даже если список форматов
  пуст или неполон; `doctor` и выбор завершаются `access_restricted` или
  `signature_required` соответственно. При доступном потоке поле отсутствует.
- Обычный player-запрос использует только неизменённый WEB-контекст текущей
  watch-страницы, согласованные проверенные публичные заголовки клиента и
  обычный HTML5 playbackContext (STS — только корректный JSON-целочисленный
  параметр от той же страницы, если он выдан). Некорректные/противоречивые
  необязательные поля опускаются; при отсутствующем/конфликтующем WEB-контексте
  player-запрос не выполняется. Другая клиентская идентичность не подбирается.
- У задачи YouTube появляется `selected_formats` после выбора. Это ID и свойства
  представлений, без URL. Выбранные HTTP-потоки сохраняются на повторах; у HLS/DASH
  фиксируется ID манифеста, выбор внутри него при повторе значения не обещает.
- Основной готовый артефакт YouTube содержит `media` с полученными через ffprobe
  семейством демультиплексора, длительностью и наличием/кодеками аудио и видео.
  Это проверка контейнера и потоков, не полное декодирование всего файла.
- Ошибка может содержать `stage`, `upstream_status`, `retry_after_seconds`.
  Watch и player отличены от медиассылок: например, 403 страницы не ведёт к
  обновлению ссылки, а 403 медиа допускает одно обычное обновление того же формата.
  Длительную паузу, указанную в Retry-After, сервис сообщает, а не игнорирует.
- Только если YouTube возвращает точную пару UNPLAYABLE и
  `The page needs to be reloaded.`, без признаков защиты или дополнительной причины отказа, экстрактор может один раз
  загрузить ту же watch-страницу заново и использовать новый выданный контекст
  в обычном player-запросе. Признаки DRM, необходимость преобразования
  защищённой подписи и дополнительная причина отказа из исходного watch
  учитываются и после player-запроса, даже если в нём их уже нет.
  Вложенная причина в playerErrorMessageRenderer допускается только пустая
  либо точно дублирующая указанную причину. Повторный отказ остаётся
  access_restricted, retryable=false. Необязательные поля
  upstream_playability_status и upstream_playability_reason содержат только
  эти фиксированные значения и могут присутствовать, даже если предыдущая
  стадия уже запретила повтор. HTTP-поле upstream_status остаётся числовым кодом HTTP.
  Произвольный текст причины, URL, токены и cookies не выдаются.
- Во время задачи SSE может сообщить `refreshing_links` и `verifying_media`.

## External YouTube backend

The API shape is unchanged. The external adapter is a distinct, trusted yt-dlp + Node execution path; the native JSON-only and SABR no-request rules above do not describe the external tool's internals. The backend is an operator-only configuration,
not an API request flag. In external mode `POST /api/v1/extract` exposes
sanitized supported formats with IDs like `ext-18`; original media addresses,
headers, tokens, cookies, extractor options and approximate size values are
never exported from raw metadata. Unknown roles remain unknown, and unsupported
storyboards/duplicate IDs are excluded. Explicit selection must use an offered
available ID. The same pinned descriptor is checked on every attempt,
the child downloads only that exact representation, and the worker verifies
media tracks, dimensions, known codecs, duration and container before processing
and atomic publishing. External jobs currently reject caption/thumbnail
requests; no direct URL is handed to the native downloader.

For new automatic video jobs both YouTube backends compare complete streams
and pairs of distinct raw HTTPS video-only + audio-only tracks by resolution,
frame rate, codec compatibility and bitrate. HLS/DASH may be used as complete
single streams, never as one member of a pair. The `youtube.max_height` cap
in external mode defaults to 4320 and uses the shorter side when both dimensions are known, otherwise height;
stored and verified dimensions remain unchanged. The selector budgets against
the effective job limit (or `limits.max_artifact_bytes` if omitted), with conservative estimates when exact HTTP sizes
are missing, and reserves space for remuxing. Size estimates are not bindings;
actual input and final output caps still apply. Unknown-size offers are a bounded
last resort when no reliably sized choice fits. Explicit format IDs and already
pinned jobs are not reranked. For a lower selected short-side resolution, the
optional job `quality_selection` reports `selected_resolution`,
`highest_compatible_resolution`, the effective `max_output_bytes` and
`reason` (`size_limit` or `unknown_size`). The highest resolution here is a
compatible candidate under the configured quality ceiling, not the maximum
advertised raw format. A reason is saved with the pinned formats; it is not
recomputed on retries and is absent on earlier jobs and explicit selections.

A trusted network boundary is mandatory: the external process does **not**
inherit the native DNS/SSRF pinning guarantees. `trusted_egress` is an explicit
operator acknowledgment, not a firewall. Deploy behind a restricted egress
policy, including blocking LAN and cloud metadata; keep the pinned extractor,
Node and FFmpeg files local and administrator-controlled. The API cannot
supply any child program, flags, URL redirects, proxy or credentials.
The service supports only canonical single-video YouTube input to this backend.
External process-family quiescence is required before validating/publishing any
artifact. This backend runs only on Windows and Linux; Linux production needs
additional cgroup/service-manager supervision for escaped sessions and crashes.
Failures do not switch backend or silently select another format.
