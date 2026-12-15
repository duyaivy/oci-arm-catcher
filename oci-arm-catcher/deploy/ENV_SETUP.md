# Cấu hình biến môi trường OCI ARM Catcher

Hướng dẫn này áp dụng cho Oracle Cloud Free Tier và PAYG trong home region của tenancy. Các ví dụ dùng Singapore với MacBook ARM64 hoặc Ubuntu 24.04. Chọn public hoặc private subnet theo cách bạn truy cập instance. Thực hiện trong thư mục `oci-arm-catcher/` của repository. [Runbook triển khai và IAM](README.md)

## 1. Tạo file cấu hình

Nếu chưa có `catcher.env`, tạo từ mẫu và giới hạn quyền đọc. File thực tế đã được Git bỏ qua.

```bash
[ -e catcher.env ] || install -m 0600 .env.example catcher.env
```

Các giá trị mặc định là `REGION=ap-singapore-1`, `SHAPE=VM.Standard.A1.Flex`, `OCPUS=1`, `MEMORY_GB=6`, `BOOT_VOLUME_GB=50`, `UBUNTU_VERSION=24.04`, `INSTANCE_COUNT=1` và `ASSIGN_PUBLIC_IP=false`. `DISPLAY_NAME` là tên bạn tự đặt. `RETRY_INTERVAL=300` là khoảng chờ giữa các lỗi thiếu capacity. `MAX_RUNTIME_SECONDS=604800` và `MAX_ATTEMPTS=2016` đặt hai giới hạn dừng. Có thể bỏ `STATE_DIR` để dùng thư mục do systemd quản lý trên VPS (`/var/lib/oci-arm-catcher`) hoặc thư mục dữ liệu của user trên macOS (`~/Library/Application Support/oci-arm-catcher`). Nếu đặt `STATE_DIR`, dùng đường dẫn tuyệt đối hoặc bắt đầu bằng `~/` và giữ nguyên thư mục khi chạy lại.

## 2. Lấy dữ liệu từ Oracle

Giữ `OCPUS=1`, `MEMORY_GB=6`, `BOOT_VOLUME_GB=50` và `INSTANCE_COUNT=1` khi phục hồi hunt hiện tại. Có thể đặt `OCPUS=2` và `MEMORY_GB=12` cho hunt sau khi còn đủ quota. Việc thay cấu hình đích cần đối chiếu journal và OCI trước khi mở hunt mới. Catcher cộng usage của root compartment qua các AD trong home region. Tổng sau cấp phát phải trong trần 2 A1 OCPU, 12 GB RAM và 100 GB boot + block.

| Biến | Cách lấy |
| --- | --- |
| `COMPARTMENT_ID` | Trong Console, vào **Identity & Security → Compartments**, chọn compartment sẽ chứa VPS rồi copy OCID dạng `ocid1.compartment…`. |
| `AVAILABILITY_DOMAIN` | Chạy `discover` ở bước 4, copy đầy đủ tên AD gồm tiền tố trước dấu `:`. Nếu chọn nhiều AD, đặt `AVAILABILITY_DOMAINS` thành danh sách phân cách bằng dấu phẩy. Biến này được ưu tiên khi cả hai cùng được đặt. |
| `SUBNET_ID` | Trong region **Singapore**, vào **Networking → Virtual Cloud Networks → VCN → Subnets** rồi copy OCID của subnet dạng `ocid1.subnet…`. Nếu subnet ở compartment khác, cấp quyền IAM mạng theo runbook. |
| `ASSIGN_PUBLIC_IP` | `false` dùng được trên cả public và private subnet. `true` yêu cầu subnet hỗ trợ Public IPv4 và cấp một địa chỉ IPv4 ephemeral cho VNIC chính. |
| `IMAGE_ID` | Chọn image Ubuntu 24.04 **aarch64** mà `discover` trả về ở Singapore. Có thể lấy từ trang image Oracle bằng cách chọn bản `Canonical-Ubuntu-24.04-aarch64-…` và copy OCID ở dòng `ap-singapore-1`. |

[Tìm OCID trong Console](https://docs.oracle.com/en-us/iaas/Content/GSG/Tasks/contactingsupport_topic-Locating_Oracle_Cloud_Infrastructure_IDs.htm) · [Ubuntu 24.04 Platform Images](https://docs.oracle.com/en-us/iaas/images/ubuntu-2404/index.htm) · [Mô hình subnet của OCI](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/core/models/oci.core.models.Subnet.html)

Oracle công bố địa chỉ Public IPv4 của OCI không có phí riêng. Catcher cấp IPv4 ephemeral khi launch sau khi xác minh subscription, home region, subnet và quota. Lưu lượng outbound có hạn mức riêng 10 TB/tháng. Nếu cần kết nối Internet trực tiếp, dùng Internet Gateway, route và quy tắc ingress phù hợp trong VCN. [OCI Public IPs](https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/managingpublicIPs.htm) · [Hướng dẫn VCN của Oracle](https://blogs.oracle.com/developers/setting-up-a-virtual-cloud-network-vcn-in-oci) · [Always Free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm)

## 3. Chuẩn bị API signing key và SSH key

**API signing key.** Trên macOS, dùng profile `~/.oci/config` và signing key hiện có nếu đã cấu hình. Trên Ubuntu, chuẩn bị profile cho user dịch vụ theo hướng dẫn dưới đây. Trong OCI Console, dùng user dịch vụ đã cấp IAM, mở **My profile → API Keys → Add API Key**. Tạo cặp RSA mới hoặc đăng ký RSA public key bạn đã tạo. Copy **Configuration file preview** vào `oci.config`, chỉnh `region` và `key_file`. Các mục `user`, `fingerprint` và `tenancy` lấy nguyên giá trị từ preview. [Oracle API Signing Key](https://docs.oracle.com/en-us/iaas/Content/API/Concepts/apisigningkey.htm)

```ini
[DEFAULT]
user=ocid1.user.oc1..REPLACE
fingerprint=REPLACE
tenancy=ocid1.tenancy.oc1..REPLACE
region=ap-singapore-1
key_file=/etc/oci-arm-catcher/api.pem
```

Cài `oci.config` và private PEM lần lượt vào `/etc/oci-arm-catcher/oci.config` và `/etc/oci-arm-catcher/api.pem`. Cả hai file thuộc user `oci-arm-catcher` với mode `0600`. Các lệnh cài file và chính sách IAM có trong [runbook triển khai](README.md).

**SSH key.** Dùng OpenSSH public key sẵn có hoặc chạy `ssh-keygen -t ed25519 -f ~/.ssh/oci-arm-catcher` trên máy dùng để SSH. Copy file `oci-arm-catcher.pub` lên Ubuntu và cài tại `/etc/oci-arm-catcher/ssh.pub` theo `SSH_KEY_FILE`. Trên macOS, đặt `SSH_KEY_FILE` thành đường dẫn file `.pub` của bạn, ví dụ `~/.ssh/oci-arm-catcher.pub`. Giữ private SSH key trên máy dùng để SSH.

## 4. Discovery và dry-run

Trên macOS, build và kiểm tra bằng profile local. Bỏ `--private` trong lệnh `discover` để chọn public subnet.

```bash
cargo build --release --locked
./target/release/oci-arm-catcher --env-file catcher.env --oci-config "$HOME/.oci/config" check
./target/release/oci-arm-catcher --env-file catcher.env --oci-config "$HOME/.oci/config" \
  discover --private --compartment-id 'DÁN_COMPARTMENT_OCID'
./target/release/oci-arm-catcher --env-file catcher.env --oci-config "$HOME/.oci/config" dry-run
```

Trên Ubuntu, xác minh kết nối bằng profile dịch vụ sau khi cài binary. Bỏ `--private` nếu dùng public subnet.

```bash
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher \
  --oci-config /etc/oci-arm-catcher/oci.config check

sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher \
  --oci-config /etc/oci-arm-catcher/oci.config \
  discover --private --compartment-id 'DÁN_COMPARTMENT_OCID'
```

Chọn subnet và copy các giá trị cần thiết vào `catcher.env`. Cài file vào đường dẫn systemd rồi chạy dry-run.

```bash
sudo test -e /etc/oci-arm-catcher/catcher.env || \
  sudo install -o root -g oci-arm-catcher -m 0640 catcher.env /etc/oci-arm-catcher/catcher.env

sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher \
  --env-file /etc/oci-arm-catcher/catcher.env \
  --oci-config /etc/oci-arm-catcher/oci.config dry-run
```

Dry-run chỉ đọc OCI để kiểm tra profile, home region, subscription, image, subnet, hạn mức và billing nếu bật. OCI OSP phải xác nhận một subscription duy nhất ở trạng thái `FREE_TIER/PROMO` hoặc `PAYG/UPGRADED`. Trên PAYG, đặt `BILLING_MONITOR_ENABLED=true` và cấp IAM `Allow group Catcher to read usage-report in tenancy`. Dữ liệu thực tế USD phải xác minh được với cùng profile mà systemd dùng. Trên Free Tier, monitor là tùy chọn vì tenancy có thể chưa có dữ liệu Cost Analysis. [Mô hình OSP SubscriptionSummary](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/osp_gateway/models/oci.osp_gateway.models.SubscriptionSummary.html) · [IAM Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm#Required_IAM_Policy)

Nếu gặp dữ liệu chi phí trống, lỗi quyền đọc hoặc tiền tệ khác USD sau nâng cấp, giữ hunt ở trạng thái dừng cho tới khi Cost Analysis trả dữ liệu dùng được. Chi phí USD dương làm dừng cấp phát và đưa cảnh báo vào hàng đợi Discord. Chi phí có thể được OCI ghi nhận trễ tới 48 giờ. Dịch vụ hunt không quản lý vòng đời của VPS đã tạo. [Phục hồi journal sau khi nâng cấp](README.md#6-cập-nhật-rollback-và-phục-hồi) · [OCI Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

## 5. Discord Notify MCP

Giữ `MCP_ENDPOINT=https://github-discord-notify-bot.onrender.com/mcp` và `NOTIFICATION_AGENT=custom`. Dùng access token scope `mcp` do Discord Notify cấp. Thứ tự tìm credential:

1. systemd `LoadCredential=mcp-token:/etc/oci-arm-catcher/mcp-token`. File nguồn thuộc `root`, mode `0600`.
2. `MCP_TOKEN_FILE` từ biến môi trường của tiến trình, sau đó từ `catcher.env`. Dùng file riêng mode `0600`, thuộc user chạy lệnh.
3. `MCP_TOKEN` từ biến môi trường của tiến trình.
4. `MCP_TOKEN` trong `catcher.env`. File phải thuộc user chạy lệnh và có mode `0600`.

Giữ `NOTIFICATION_ENABLED=false` đến khi route đã được xác minh. Trên macOS, chạy `./target/release/oci-arm-catcher --env-file catcher.env check-notify`. Trên Ubuntu, kiểm tra bằng cùng credential với timer.

```bash
sudo systemd-run --wait --pipe \
  --property=User=oci-arm-catcher --property=Group=oci-arm-catcher \
  --property=LoadCredential=mcp-token:/etc/oci-arm-catcher/mcp-token \
  /usr/local/bin/oci-arm-catcher \
  --env-file /etc/oci-arm-catcher/catcher.env check-notify
```

Sau khi `check-notify` xác nhận route `custom`, đổi `NOTIFICATION_ENABLED=true` trong file đang dùng trên Ubuntu và bật timer theo runbook. Nếu route chưa có thread, cấu hình thread cho `custom` trong hệ thống Discord Notify trước. [OAuth metadata của Discord Notify](https://github-discord-notify-bot.onrender.com/.well-known/oauth-protected-resource/mcp) · [Runbook systemd](README.md)
