# Cấu hình biến môi trường OCI ARM Catcher

Hướng dẫn này dùng Ubuntu 24.04, Oracle Cloud Free Tier ở Singapore và một subnet private mà Jump Host truy cập được. Thực hiện trong thư mục `oci-arm-catcher/` của repository. Phần tạo user dịch vụ, cài binary, IAM và systemd nằm trong [runbook triển khai](README.md).

## 1. Tạo file cấu hình

Nếu chưa có `catcher.env`, tạo từ mẫu và giới hạn quyền đọc. File thực tế đã được Git bỏ qua.

```bash
[ -e catcher.env ] || install -m 0600 .env.example catcher.env
```

Các giá trị mặc định là `REGION=ap-singapore-1`, `SHAPE=VM.Standard.A1.Flex`, `OCPUS=1`, `MEMORY_GB=6`, `BOOT_VOLUME_GB=50`, `UBUNTU_VERSION=24.04`, `INSTANCE_COUNT=1` và `ASSIGN_PUBLIC_IP=false`. `DISPLAY_NAME` là tên bạn tự đặt. `RETRY_INTERVAL=300` là khoảng chờ giữa các lỗi thiếu capacity. `MAX_RUNTIME_SECONDS=604800` và `MAX_ATTEMPTS=2016` đặt hai giới hạn dừng. `STATE_DIR=/var/lib/oci-arm-catcher` là thư mục journal trên Ubuntu do systemd quản lý.

## 2. Lấy dữ liệu từ Oracle

| Biến | Cách lấy |
| --- | --- |
| `COMPARTMENT_ID` | Trong Console, vào **Identity & Security → Compartments**, chọn compartment sẽ chứa VPS rồi copy OCID dạng `ocid1.compartment…`. |
| `AVAILABILITY_DOMAIN` | Chạy `discover` ở bước 4, copy đầy đủ tên AD gồm tiền tố trước dấu `:`. Nếu chọn nhiều AD, đặt `AVAILABILITY_DOMAINS` thành danh sách phân cách bằng dấu phẩy. Biến này được ưu tiên khi cả hai cùng được đặt. |
| `SUBNET_ID` | Chọn region **Singapore**, vào **Networking → Virtual Cloud Networks → VCN → Subnets**, mở subnet **Private** mà Jump Host truy cập được rồi copy OCID dạng `ocid1.subnet…`. Nếu subnet ở compartment khác, lấy ở Console và cấp quyền IAM mạng theo runbook. |
| `IMAGE_ID` | Chọn image Ubuntu 24.04 **aarch64** mà `discover` trả về ở Singapore. Có thể lấy từ trang image Oracle bằng cách chọn bản `Canonical-Ubuntu-24.04-aarch64-…` và copy OCID ở dòng `ap-singapore-1`. |

[Tìm OCID trong Console](https://docs.oracle.com/en-us/iaas/Content/GSG/Tasks/contactingsupport_topic-Locating_Oracle_Cloud_Infrastructure_IDs.htm) · [Ubuntu 24.04 Platform Images](https://docs.oracle.com/en-us/iaas/images/ubuntu-2404/index.htm) · [Mô hình subnet của OCI](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/core/models/oci.core.models.Subnet.html)

## 3. Chuẩn bị API signing key và SSH key

**API signing key.** Trong OCI Console, dùng user dịch vụ đã cấp IAM, mở **My profile → API Keys → Add API Key**. Tạo cặp RSA mới hoặc đăng ký RSA public key bạn đã tạo. Copy **Configuration file preview** vào `oci.config`, chỉnh `region` và `key_file`. Các mục `user`, `fingerprint` và `tenancy` lấy nguyên giá trị từ preview. [Oracle API Signing Key](https://docs.oracle.com/en-us/iaas/Content/API/Concepts/apisigningkey.htm)

```ini
[DEFAULT]
user=ocid1.user.oc1..REPLACE
fingerprint=REPLACE
tenancy=ocid1.tenancy.oc1..REPLACE
region=ap-singapore-1
key_file=/etc/oci-arm-catcher/api.pem
```

Cài `oci.config` và private PEM lần lượt vào `/etc/oci-arm-catcher/oci.config` và `/etc/oci-arm-catcher/api.pem`. Cả hai file thuộc user `oci-arm-catcher` với mode `0600`. Các lệnh cài file và chính sách IAM có trong [runbook triển khai](README.md).

**SSH key.** Dùng OpenSSH public key sẵn có hoặc chạy `ssh-keygen -t ed25519 -f ~/.ssh/oci-arm-catcher` trên máy dùng để SSH. Copy file `oci-arm-catcher.pub` lên Ubuntu và cài tại `/etc/oci-arm-catcher/ssh.pub` theo `SSH_KEY_FILE`. Giữ private SSH key trên máy kết nối qua Jump Host.

## 4. Discovery và dry-run

Sau khi cài binary và profile OCI trên Ubuntu, xác minh kết nối và lấy các giá trị theo compartment đã chọn.

```bash
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher \
  --oci-config /etc/oci-arm-catcher/oci.config check

sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher \
  --oci-config /etc/oci-arm-catcher/oci.config \
  discover --private --compartment-id 'DÁN_COMPARTMENT_OCID'
```

Chọn subnet và copy các giá trị cần thiết vào `catcher.env`. Cài file vào đường dẫn systemd rồi chạy dry-run.

```bash
sudo install -o root -g oci-arm-catcher -m 0640 \
  catcher.env /etc/oci-arm-catcher/catcher.env

sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher \
  --env-file /etc/oci-arm-catcher/catcher.env \
  --oci-config /etc/oci-arm-catcher/oci.config dry-run
```

Dry-run chỉ đọc OCI để kiểm tra profile, region, subscription, image, subnet và hạn mức. `BILLING_MONITOR_ENABLED=false` giữ truy vấn Usage API tùy chọn ở trạng thái tắt. Bật nó sau khi đã cấp quyền đọc dữ liệu chi phí và cần cảnh báo chi phí ghi nhận.

## 5. Discord Notify MCP

Giữ `MCP_ENDPOINT=https://github-discord-notify-bot.onrender.com/mcp` và `NOTIFICATION_AGENT=custom`. Đặt `NOTIFICATION_ENABLED=false` cho đến khi test thành công. Lấy access token scope `mcp` từ quy trình xác thực của Discord Notify. Cài token dưới dạng file riêng `/etc/oci-arm-catcher/mcp-token`, owner `root`, mode `0600`. Worker đọc file qua systemd `LoadCredential`. Với lệnh chạy thủ công ngoài systemd, có thể đặt `MCP_TOKEN_FILE` trỏ đến file token mode `0600` do user chạy lệnh sở hữu.

```bash
sudo systemd-run --wait --pipe \
  --property=User=oci-arm-catcher --property=Group=oci-arm-catcher \
  --property=LoadCredential=mcp-token:/etc/oci-arm-catcher/mcp-token \
  /usr/local/bin/oci-arm-catcher \
  --env-file /etc/oci-arm-catcher/catcher.env check-notify
```

Sau khi `check-notify` xác nhận route `custom`, đổi `NOTIFICATION_ENABLED=true` trong file đang dùng trên Ubuntu và bật timer theo runbook. Nếu route chưa có thread, cấu hình thread cho `custom` trong hệ thống Discord Notify trước. [OAuth metadata của Discord Notify](https://github-discord-notify-bot.onrender.com/.well-known/oauth-protected-resource/mcp) · [Runbook systemd](README.md)
