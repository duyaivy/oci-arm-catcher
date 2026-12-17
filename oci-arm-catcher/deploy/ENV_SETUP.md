# Cấu hình biến môi trường OCI ARM Catcher

Hướng dẫn này áp dụng cho Oracle Cloud Free Tier và PAYG trong home region của tenancy. Các ví dụ dùng Singapore với MacBook ARM64 hoặc Ubuntu 24.04. Chọn public hoặc private subnet theo cách bạn truy cập instance. Thực hiện trong thư mục `oci-arm-catcher/` của repository. [Runbook triển khai và IAM](README.md)

## 1. Tạo file cấu hình

Nếu chưa có `catcher.env`, tạo từ mẫu và giới hạn quyền đọc. File thực tế đã được Git bỏ qua.

```bash
[ -e catcher.env ] || install -m 0600 .env.example catcher.env
```

Các giá trị mặc định là `REGION=ap-singapore-1`, `SHAPE=VM.Standard.A1.Flex`, `OCPUS=1`, `MEMORY_GB=6`, `BOOT_VOLUME_GB=50`, `UBUNTU_VERSION=24.04`, `INSTANCE_COUNT=1` và `ASSIGN_PUBLIC_IP=false`. `DISPLAY_NAME` là tên bạn tự đặt. `RETRY_INTERVAL=300` là khoảng chờ giữa các lỗi thiếu capacity. `MAX_RUNTIME_SECONDS=604800` và `MAX_ATTEMPTS=2016` đặt hai giới hạn dừng. Có thể bỏ `STATE_DIR` để dùng thư mục do systemd quản lý trên VPS (`/var/lib/oci-arm-catcher`) hoặc thư mục dữ liệu của user trên macOS (`~/Library/Application Support/oci-arm-catcher`). Nếu đặt `STATE_DIR`, dùng đường dẫn tuyệt đối hoặc bắt đầu bằng `~/` và giữ nguyên thư mục khi chạy lại.

## 2. Xác minh PAYG và cấu hình billing

Chế độ mặc định `SUBSCRIPTION_VERIFICATION=osp` yêu cầu OCI OSP xác nhận đúng một subscription `FREE_TIER/PROMO` hoặc `PAYG/UPGRADED`. HTTP 404 `NotAuthorizedOrNotFound` làm bước OSP dừng. Nếu IAM user của bot gặp lỗi này, quản trị viên dùng **Billing & Cost Management → Subscriptions** trong OCI Console để xác nhận gói Pay As You Go đã hoạt động và đối chiếu tenancy OCID cùng home region. Sau đó, quản trị viên mới ghi xác nhận vào `catcher.env` do root quản lý. Bot vẫn dùng API key của IAM user riêng để kiểm tra home region trực tiếp với OCI. [OSP SubscriptionSummary](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/osp_gateway/models/oci.osp_gateway.models.SubscriptionSummary.html)

```dotenv
SUBSCRIPTION_VERIFICATION=manual-payg
PAYG_VERIFIED_TENANCY=ocid1.tenancy.oc1..REPLACE
PAYG_VERIFIED_HOME_REGION=ap-singapore-1
PAYG_VERIFIED_AT=YYYY-MM-DDTHH:MM:SSZ
PAYG_VERIFIED_UNTIL=YYYY-MM-DDTHH:MM:SSZ
BILLING_MONITOR_ENABLED=true
BILLING_CURRENCY=SGD
```

Thay tenancy và region bằng giá trị đã xác minh. Điền thời điểm quản trị viên đã kiểm tra và hạn hiệu lực theo RFC3339. Trước khi gia hạn, xác minh lại trong Console rồi cập nhật hai mốc thời gian. Hai chế độ PAYG đều cần quyền `Allow group Catcher to read usage-report in tenancy`. Dùng đúng mã tiền từ Usage API, ví dụ `SGD`, `USD` hoặc `EUR`. Monitor đối chiếu mã tiền của phản hồi trực tiếp. [IAM Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm#Required_IAM_Policy)

### Chấp thuận chi phí lịch sử

Chạy `dry-run` với cấu hình trên để xem dòng dương đầu tiên và thông tin UTC date, SKU nếu OCI trả về. Để duyệt baseline, đối chiếu từng dòng trong phản hồi `RequestSummarizedUsages` với `granularity=DAILY`, `queryType=COST`, `isAggregateByTime=false` và `groupBy=["skuPartNumber","currency","resourceId"]`. Tài khoản quản trị có thể đối chiếu trên máy riêng. VPS tiếp tục dùng quyền đọc Cost Analysis của IAM user dịch vụ. [Usage API](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm#Using_the_API)

Nếu đã có OCI CLI, có thể dùng profile đọc Cost Analysis để lấy các dòng lịch sử. Điền tenancy và khoảng ngày UTC chứa khoản chi phí. Mốc kết thúc là ngày liền sau ngày cuối cần xem. Nếu OCI trả con trỏ trang tiếp theo, chạy tiếp với `--page`. [OCI CLI Usage API](https://docs.oracle.com/en-us/iaas/tools/oci-cli/latest/oci_cli_docs/cmdref/usage-api/usage-summary/request-summarized-usages.html)

```bash
oci usage-api usage-summary request-summarized-usages \
  --tenant-id 'ocid1.tenancy.oc1..REPLACE' \
  --time-usage-started 'YYYY-MM-DDT00:00:00Z' \
  --time-usage-ended 'YYYY-MM-DDT00:00:00Z' \
  --granularity DAILY --query-type COST --is-aggregate-by-time false \
  --group-by '["skuPartNumber","currency","resourceId"]'
```

Sau khi xác minh, thêm một dòng JSON có tenancy, currency và danh sách từng khoản lịch sử. Ví dụ dưới đây dùng số tiền minh họa. Thay ngày UTC, SKU và resource ID bằng dữ liệu thực tế. Chỉ dùng `null` khi OCI để trống resource ID. Nếu số tiền tổng hợp thành nhiều dòng, ghi từng dòng với số tiền gốc của nó.

```dotenv
BILLING_BASELINE={"tenancy":"ocid1.tenancy.oc1..REPLACE","currency":"SGD","rows":[{"date":"YYYY-MM-DD","sku":"SKU_FROM_OCI","resource_id":null,"amount":0.012345678901}]}
```

Baseline chỉ chấp nhận ngày UTC đã kết thúc và khớp chính xác từng dòng dương. Thay đổi số tiền, một dòng trùng lặp hoặc một khoản dương ở ngày, SKU hay tài nguyên khác đều làm hunt dừng. Tín dụng và khoản âm không bù cho dòng dương mới. Journal khóa currency và baseline sau mẫu billing dùng được đầu tiên, kể cả khi mẫu đó làm hunt dừng. Có thể thêm baseline xác nhận khi phục hồi một journal từ phiên bản cũ chưa có khóa này. Khi journal đã khóa, giữ cấu hình đã xác nhận và đối chiếu OCI trước khi quyết định tạo hunt mới.

## 3. Lấy dữ liệu từ Oracle

Giữ `OCPUS=1`, `MEMORY_GB=6`, `BOOT_VOLUME_GB=50` và `INSTANCE_COUNT=1` khi phục hồi hunt hiện tại. Có thể đặt `OCPUS=2` và `MEMORY_GB=12` cho hunt sau khi còn đủ quota. Việc thay cấu hình đích cần đối chiếu journal và OCI trước khi mở hunt mới. Catcher cộng usage của root compartment qua các AD trong home region. Tổng sau cấp phát phải trong trần 2 A1 OCPU, 12 GB RAM và 100 GB boot + block.

| Biến | Cách lấy |
| --- | --- |
| `COMPARTMENT_ID` | Trong Console, vào **Identity & Security → Compartments**, chọn compartment sẽ chứa VPS rồi copy OCID dạng `ocid1.compartment…`. |
| `AVAILABILITY_DOMAIN` | Chạy `discover` ở bước 5, copy đầy đủ tên AD gồm tiền tố trước dấu `:`. Nếu chọn nhiều AD, đặt `AVAILABILITY_DOMAINS` thành danh sách phân cách bằng dấu phẩy. Biến này được ưu tiên khi cả hai cùng được đặt. |
| `SUBNET_ID` | Trong region **Singapore**, vào **Networking → Virtual Cloud Networks → VCN → Subnets** rồi copy OCID của subnet dạng `ocid1.subnet…`. Nếu subnet ở compartment khác, cấp quyền IAM mạng theo runbook. |
| `ASSIGN_PUBLIC_IP` | `false` dùng được trên cả public và private subnet. `true` yêu cầu subnet hỗ trợ Public IPv4 và cấp một địa chỉ IPv4 ephemeral cho VNIC chính. |
| `IMAGE_ID` | Chọn image Ubuntu 24.04 **aarch64** mà `discover` trả về ở Singapore. Có thể lấy từ trang image Oracle bằng cách chọn bản `Canonical-Ubuntu-24.04-aarch64-…` và copy OCID ở dòng `ap-singapore-1`. |

[Tìm OCID trong Console](https://docs.oracle.com/en-us/iaas/Content/GSG/Tasks/contactingsupport_topic-Locating_Oracle_Cloud_Infrastructure_IDs.htm) · [Ubuntu 24.04 Platform Images](https://docs.oracle.com/en-us/iaas/images/ubuntu-2404/index.htm) · [Mô hình subnet của OCI](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/core/models/oci.core.models.Subnet.html)

Oracle công bố địa chỉ Public IPv4 của OCI không có phí riêng. Catcher cấp IPv4 ephemeral khi launch sau khi xác minh subscription, home region, subnet và quota. Lưu lượng outbound có hạn mức riêng 10 TB/tháng. Nếu cần kết nối Internet trực tiếp, dùng Internet Gateway, route và quy tắc ingress phù hợp trong VCN. [OCI Public IPs](https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/managingpublicIPs.htm) · [Hướng dẫn VCN của Oracle](https://blogs.oracle.com/developers/setting-up-a-virtual-cloud-network-vcn-in-oci) · [Always Free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm)

## 4. Chuẩn bị API signing key và SSH key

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

## 5. Discovery và dry-run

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

Dry-run chỉ đọc OCI để kiểm tra profile, home region, subscription, image, subnet, hạn mức và billing nếu bật. Dùng cùng profile mà systemd sẽ dùng để kiểm tra dữ liệu chi phí theo mã tiền đã cấu hình. Monitor là tùy chọn trên Free Tier.

Nếu gặp dữ liệu chi phí trống, lỗi quyền đọc hoặc tiền tệ khác cấu hình, PAYG dừng cho tới khi xác minh được dữ liệu. Chi phí dương ngoài baseline làm dừng cấp phát và đưa cảnh báo vào hàng đợi Discord. Chi phí có thể được OCI ghi nhận trễ tới 48 giờ. VPS đã cấp phát tiếp tục ở trạng thái do OCI quản lý. [Phục hồi journal sau khi nâng cấp](README.md#6-vps2-upgrade-and-rollback) · [OCI Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

## 6. Discord Notify MCP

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

## 7. Resize và cấu hình theo tài khoản

Giữ file cấu hình, signing profile, khóa và baseline đã xác minh. Dùng `list-instances` để chọn đúng OCID trong `COMPARTMENT_ID`. Thêm các dòng sau vào `resize.d/NAME.env` cạnh `catcher.env` cho mỗi target. Service mặc định vẫn đọc các dòng này trực tiếp từ `catcher.env`.

```dotenv
RESIZE_INSTANCE_ID=ocid1.instance.oc1.ap-singapore-1.replace
RESIZE_TARGET_OCPUS=2
RESIZE_TARGET_MEMORY_GB=12
RESIZE_RETRY_INTERVAL=285
RESIZE_MAX_RUNTIME_SECONDS=2592000
RESIZE_MAX_ATTEMPTS=9095
```

`resize --resize-profile NAME --dry-run` kiểm tra CPU/RAM thực tế, trạng thái `RUNNING`, boot volume hiện tại, quota AD/vùng và billing. Sau khi duyệt dry-run, dùng `oci-arm-catcher-resize@NAME.service`. Tên profile là ID journal mặc định. OCI có thể reboot máy khi đổi shape. Dùng `--profile NAME` với `--env-file /path/to/NAME.env` cho tài khoản khác, với attestation và baseline riêng. Các worker thao tác trên cùng tenancy phải dùng một `STATE_DIR`. Trình gửi Discord trong thư mục này xử lý tất cả outbox, vì vậy chỉ dùng chung thư mục với những cấu hình được phép gửi đến cùng nơi. [VPS2 upgrade and rollback](README.md#6-vps2-upgrade-and-rollback)

Bật `oci-arm-catcher-billing.timer` để đọc chi phí và quota kể cả sau khi worker đã kết thúc. Cost Analysis có thể trễ. Dữ liệu posted hợp lệ chỉ phản ánh các dòng OCI đã cung cấp. Dữ liệu rỗng, quá cũ, sai tiền tệ hoặc forecast chặn PAYG. Khi phát hiện chi phí chưa duyệt, xem OCI Cost Analysis và Budget. Sau khi xử lý, `billing --review` yêu cầu kiểm tra mới thành công trước khi gỡ chặn. Giới hạn cung cấp và quota không bảo đảm tài khoản PAYG miễn phí. [OCI Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)
