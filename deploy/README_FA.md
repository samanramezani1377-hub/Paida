# انتشار نسخه و نصب روی VPS

## ۱. ساخت یک نسخه (روی GitHub)
Actions ← **Release** ← Run workflow (روی `main`).
- شماره نسخه خودکار است: `v0.1.1`، `v0.1.2`، …
- فقط وقتی اجرا می‌شود که CI همان commit سبز باشد (برای عبور: `skip_ci_check`).
- خروجی: برنامه‌ی `paida-linux-x86_64` و `SHA256SUMS` در صفحه‌ی Releases.

## ۲. نصب اولیه روی VPS
```sh
curl -fsSL https://raw.githubusercontent.com/samanramezani1377-hub/Paida/main/deploy/install.sh | sudo bash
```
کاربر `paida`، مسیرها، سرویس systemd، ابزار `paida-update` و آخرین نسخه نصب می‌شود؛ سرویس هنوز روشن نمی‌شود. بعد: `paida.env` را ویرایش کن، داده را در `/var/lib/paida/data` بگذار، مدیر را با `admin-init` بساز و `systemctl enable --now paida`.

## ۳. نصب یا تعویض نسخه از ترمینال VPS
```sh
sudo paida-update list              # نسخه‌های منتشرشده
sudo paida-update apply v0.1.3      # نصب یک نسخه (یا latest)
sudo paida-update rollback          # برگشت به نسخه‌ی قبلی
sudo paida-update status
```
## ۴. نصب یا تعویض نسخه از پنل
پنل ← «داده و نسخه‌ها» ← نسخه را انتخاب کن ← «نصب این نسخه» (فقط مدیر کل، و فقط وقتی صف عملیات خالی است).

## نحوه‌ی کار (برای هر دو مسیر یکسان است)
دانلود → بررسی SHA-256 → اجرای `--version` با کاربر سرویس → تعویض اتمیک پیوند `/opt/paida/current` → restart → بررسی `/health`. اگر سالم نشد، خودکار به نسخه‌ی قبلی برمی‌گردد. داده و دیتابیس هیچ‌وقت دست نمی‌خورند. پنج نسخه‌ی آخر روی دیسک می‌مانند. نتیجه در `/var/lib/paida/update/status.json` و `/var/log/paida/update.log` است.

## تست دستی پنل
Actions ← **Admin Human Test**. نیاز به secret مخزن `PAIDA_TEST_ADMIN_PASSWORD` دارد؛ نام کاربری `manager`.

## محدودیت‌های شناخته‌شده
- Jobهای crawl پنل با `systemd-run --scope` اجرا می‌شوند و با کاربر غیر root روی VPS بدون تنظیم بیشتر اجرا نمی‌شوند.
- دسترسی پنل فقط از WireGuard و HTTPS هنوز در این مرحله پیاده نشده است.
- ابزار `paida-update` خودش با نسخه‌ها به‌روز نمی‌شود؛ برای تازه‌کردنش `install.sh` را دوباره اجرا کن.
