# Vận hành trên Ubuntu 24.04

Xem [hướng dẫn lấy giá trị cho catcher.env](ENV_SETUP.md) để điền file cấu hình trước khi cài.

Dịch vụ chạy với user riêng và đọc cấu hình ở `/etc/oci-arm-catcher`. Chỉ cần ra ngoài qua HTTPS tới OCI và, nếu bật thông báo, tới Discord Notify MCP. Dùng public hoặc private subnet có sẵn. Bật `ASSIGN_PUBLIC_IP=true` nếu muốn VNIC chính nhận Public IPv4 ephemeral trên public subnet. Với `false`, dùng đường truy cập private như Jump Host. VCN, Internet Gateway, NAT, load balancer, backup, DNS và luật inbound được quản lý riêng trong OCI.

## 1. Chuẩn bị OCI

1. Trong OCI Console tạo compartment dành riêng cho catcher, một IAM group và một người dùng dịch vụ riêng với quyền tối thiểu. Xác minh tenancy ở **Billing & Cost Management → Subscriptions** và **Tenancy → Home Region**. Chế độ mặc định yêu cầu OSP báo đúng một subscription `FREE_TIER/PROMO` hoặc `PAYG/UPGRADED`. Bot đọc home region trực tiếp từ OCI ở cả hai chế độ. [OSP SubscriptionSummary](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/osp_gateway/models/oci.osp_gateway.models.SubscriptionSummary.html)
2. Dùng **My profile → API keys → Add API key** cho người dùng chuyên dụng, đăng ký public key ký API. Có thể tạo RSA 2048 offline bằng `umask 077; openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out api.pem; openssl pkey -in api.pem -pubout -out api.pub`. Giữ private key ký API trên host và dùng một cặp SSH riêng cho instance. Signer hiện cần PEM đọc được không qua passphrase tương tác.
3. Tạo `oci.config` từ bản xem trước trong Console. Đặt đường dẫn tuyệt đối và region Singapore. Host service cần sở hữu file cấu hình và private key với mode `0600`; file SSH public key có thể đọc riêng bởi service. Khi xoay key, đăng ký public key mới, dừng service, thay hai file, chạy `check` và `dry-run`, tiếp tục trên cùng state, rồi thu hồi key cũ. [Oracle API Signing Key](https://docs.oracle.com/en-us/iaas/Content/API/Concepts/apisigningkey.htm)

```ini
[DEFAULT]
user=ocid1.user.oc1..replace
fingerprint=replace
tenancy=ocid1.tenancy.oc1..replace
region=ap-singapore-1
key_file=/etc/oci-arm-catcher/api.pem
```

### IAM

Ví dụ bên dưới dùng group `Catcher` và compartment `CatcherTarget` chứa instance, boot volume và subnet. Nếu subnet ở compartment khác, cấp các quyền mạng tương ứng ở compartment chứa subnet/VNIC theo cấu trúc OCI thực tế. Cài policy từ một tài khoản quản trị riêng. Dùng `check` và `dry-run` với user dịch vụ để xác minh các quyền đọc trước khi bật provisioner.

```text
Allow group Catcher to read instances in compartment CatcherTarget
Allow group Catcher to manage instances in compartment CatcherTarget where request.permission = 'INSTANCE_CREATE'
Allow group Catcher to use instances in compartment CatcherTarget where request.permission = 'INSTANCE_UPDATE'
Allow group Catcher to read instance-images in tenancy
Allow group Catcher to read app-catalog-listing in tenancy
Allow group Catcher to use subnets in compartment CatcherTarget
Allow group Catcher to use vnics in compartment CatcherTarget
Allow group Catcher to use network-security-groups in compartment CatcherTarget
Allow group Catcher to read volume-family in compartment CatcherTarget
Allow group Catcher to read resource-availability in tenancy
```

Nếu IAM user nhận 404 `NotAuthorizedOrNotFound` từ `OSP.ListSubscriptions`, giữ quyền hiện tại của bot. Quản trị viên xác minh PAYG trong Console và có thể chủ động đặt `SUBSCRIPTION_VERIFICATION=manual-payg` cùng tenancy, home region và thời hạn xác nhận. Giữ `catcher.env` thuộc `root:oci-arm-catcher` với mode `0640` khi token Discord được đọc qua `LoadCredential` hoặc file riêng. API key trên VPS tiếp tục thuộc user dịch vụ. [Cấu hình xác minh thủ công](ENV_SETUP.md#2-xác-minh-payg-và-cấu-hình-billing)

Với PAYG, bật `BILLING_MONITOR_ENABLED=true`, đặt `BILLING_CURRENCY` đúng với Usage API và cấp `Allow group Catcher to read usage-report in tenancy` để truy vấn `COST`. Trên Free Tier, quyền này chỉ cần khi dùng monitor. Dry-run kiểm tra quyền đọc. OCI xác minh `INSTANCE_CREATE` và các quyền VNIC lúc cấp phát. Log có tên thao tác như `Identity.ListRegionSubscriptions`, `OSP.ListSubscriptions`, `UsageApi.RequestSummarizedUsages` và `Limits.GetResourceAvailability`. Dùng HTTP status, code và `opc_request_id` để đối chiếu lỗi API. [Core IAM](https://docs.oracle.com/en-us/iaas/Content/Identity/Reference/corepolicyreference.htm) · [Limits IAM](https://docs.oracle.com/en-us/iaas/Content/General/service-limits/overview.htm) · [Usage API](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

### Quota và chi phí

Oracle Always Free công bố 1.500 OCPU-giờ, 9.000 GB-giờ RAM A1 mỗi tháng và 200 GB boot + block dùng chung. Catcher áp trần 2 A1 OCPU, 12 GB RAM và 100 GB boot + block cho tổng usage của root compartment qua các AD trong home region. Trước mỗi lần cấp phát, catcher còn xác minh quota ở compartment đích, Ubuntu platform ARM 22.04/24.04, tương thích A1 Flex và subnet. Boot volume dùng Balanced 10 VPUs/GB. Cấp IPv4 ephemeral cần subnet hỗ trợ IPv4 công cộng. Lưu lượng outbound có hạn mức riêng 10 TB/tháng. Kiểm tra nhãn Always Free của instance và boot volume trong Console. Usage đã tích lũy trước đó và các thao tác đồng thời của người dùng khác có thể ảnh hưởng khoản miễn phí theo tháng. [Always Free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm) · [Boot Volume Performance](https://docs.oracle.com/en-us/iaas/Content/Block/Concepts/blockvolumeperformance.htm) · [Cấp IPv4 khi launch](https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/assign-public-ip-instance-launch.htm)

Ví dụ quota cho 1 OCPU, 6 GB, boot 50 GB. Dùng Quotas Console để xác minh tên service/quota và thu hẹp điều kiện theo Singapore/AD. Quota cấp AD được áp dụng theo từng AD; vẫn kiểm tra tổng tenancy.

```text
set compute-core quota standard-a1-core-count to 1 in compartment CatcherTarget
set compute-memory quota standard-a1-memory-count to 6 in compartment CatcherTarget
set block-storage quota total-storage-gb to 50 in compartment CatcherTarget
```

Giữ OCI Budget và các cảnh báo hiện có. Catcher kiểm tra quota A1 theo AD và vùng, đối chiếu usage root với compartment đích, và thêm đúng phần CPU/RAM tăng thêm khi resize. Nếu quota vùng bằng 0, quota AD còn trống cũng không cho phép cấp phát. Dùng `oci limits definition list` và Quotas Console để xác định scope và chính sách cho tenancy. [OCI service limits](https://docs.oracle.com/en-us/iaas/Content/General/service-limits/view-tenancy.htm)

Billing đọc các ngày UTC đã kết thúc trong 62 ngày gần đây. Baseline chỉ khớp dòng chính xác theo tenancy, tiền tệ, ngày UTC, SKU, resource ID và số tiền thập phân. Dữ liệu rỗng, không đủ mới, forecast, sai tiền tệ hoặc không đọc được sẽ chặn PAYG. Dữ liệu posted có thể trễ tới 48 giờ. Quota và trần của ứng dụng không bảo đảm tổng chi phí PAYG bằng 0. [OCI Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm)

`ListLimitDefinitions` requires tenancy-level `inspect resource-availability`, which the existing `read resource-availability in tenancy` policy includes. `ListCompartments` uses the signing tenancy's `ACCESSIBLE` hierarchy, including compartments where the user already has permission to inspect a resource. The configured compartment must appear in this list. `GetInstance` and `ListInstances` reuse the existing instance read permissions. `ListBootVolumeAttachments` uses the existing instance and volume-attachment inspect permissions together with `VOLUME_INSPECT`. `GetBootVolume` also uses `VOLUME_INSPECT`, covered by the existing volume-family rule. The resize adds only `INSTANCE_UPDATE` if the dedicated user lacks it. The billing timer uses just the subscription, usage-report and limits read paths. It needs no instance or storage mutation permissions. [Core API permissions](https://docs.oracle.com/en-us/iaas/Content/Identity/policyreference/corepolicyreference_topic-Permissions_Required_for_Each_API_Operation.htm) · [Limits IAM](https://docs.oracle.com/en-us/iaas/Content/General/service-limits/overview.htm) · [Compartment discovery](https://docs.oracle.com/en-us/iaas/tools/oci-cli/latest/oci_cli_docs/cmdref/iam/compartment/list.html)

If OCI denies the compartment lookup, grant only the missing compartment-discovery permission to the existing group. [IAM compartment permissions](https://docs.oracle.com/en-us/iaas/Content/Identity/policyreference/iampolicyreference.htm)

```text
Allow group Catcher to inspect compartments in tenancy where request.operation = 'ListCompartments'
```

## 2. Build và cài file

Build checkout này trên Linux cùng kiến trúc với host dịch vụ. Cần Rust stable hỗ trợ edition 2024, tối thiểu 1.92 theo manifest, và công cụ C/linker cho `ring`. Python 3 cần cho integration test; tiến trình vận hành chỉ chạy binary. Chạy các bước kiểm thử trong [README](../README.md#development--tests) trước khi cài.

```bash
CARGO_PROFILE_RELEASE_LTO=false cargo build --release --locked --jobs 1
id -u oci-arm-catcher >/dev/null 2>&1 || sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin oci-arm-catcher
sudo install -m 0755 target/release/oci-arm-catcher /usr/local/bin/oci-arm-catcher
sudo install -d -o root -g oci-arm-catcher -m 0750 /etc/oci-arm-catcher
sudo test -e /etc/oci-arm-catcher/api.pem || \
  sudo install -o oci-arm-catcher -g oci-arm-catcher -m 0600 ./api.pem /etc/oci-arm-catcher/api.pem
sudo test -e /etc/oci-arm-catcher/oci.config || \
  sudo install -o oci-arm-catcher -g oci-arm-catcher -m 0600 ./oci.config /etc/oci-arm-catcher/oci.config
sudo test -e /etc/oci-arm-catcher/ssh.pub || \
  sudo install -o root -g oci-arm-catcher -m 0640 ./ssh.pub /etc/oci-arm-catcher/ssh.pub
sudo test -e /etc/oci-arm-catcher/catcher.env || \
  sudo install -o root -g oci-arm-catcher -m 0640 .env.example /etc/oci-arm-catcher/catcher.env
sudo install -m 0644 deploy/oci-arm-catcher.service deploy/oci-arm-catcher-*.{service,timer} /etc/systemd/system/
sudo install -D -m 0644 deploy/journald-limits.conf /etc/systemd/journald@oci-arm-catcher.conf.d/limits.conf
sudo systemctl daemon-reload
```

## 3. Discovery, kết nối và dry-run

Thay `<compartment-OCID>` bằng compartment đã tạo. Copy các OCID và AD từ output vào file mẫu đang dùng. Đặt `SSH_KEY_FILE=/etc/oci-arm-catcher/ssh.pub`. Bỏ `--private` trong lệnh `discover` nếu dùng public subnet. Giữ `STATE_DIR` hiện có khi nâng cấp. Trên bản cài mới, có thể bỏ biến này để cả hai unit dùng `StateDirectory=oci-arm-catcher`.

```bash
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config check
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config \
  --env-file /etc/oci-arm-catcher/catcher.env discover --private --compartment-id '<compartment-OCID>'
sudoedit /etc/oci-arm-catcher/catcher.env
sudo -u oci-arm-catcher /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config \
  --env-file /etc/oci-arm-catcher/catcher.env dry-run
```

`dry-run` đọc account, region, image, subnet, limits và billing nếu bật. Bản triển khai giám sát `RUNNING`, boot volume và VNIC qua API trước khi báo thành công. Sau khi cloud-init hoàn thành và đã cấu hình route cùng ingress phù hợp, dùng `ssh -J jump-user@jump-host ubuntu@instance-private-ip` cho đường private hoặc `ssh ubuntu@instance-public-ip` cho đường công cộng.

## 4. Discord Notify MCP

Endpoint trả HTTP 401 khi thiếu bearer và công bố OAuth metadata với scope `mcp`, PKCE S256, authorization code và refresh token. Lấy access token bằng quy trình do chủ Discord Notify cung cấp. Với token ngắn hạn, quy trình cấp lại/refresh và thay file phải do hệ thống quản lý credential thực hiện. Catcher đọc token mới mỗi lần chạy timer. Dịch vụ systemd đọc token qua `LoadCredential`. Khi chạy thủ công, có thể dùng `MCP_TOKEN_FILE`, biến môi trường `MCP_TOKEN` hoặc `MCP_TOKEN` trong file cấu hình riêng mode `0600`. Chi tiết ở [hướng dẫn biến môi trường](ENV_SETUP.md#6-discord-notify-mcp).

```bash
sudo test -e /etc/oci-arm-catcher/mcp-token || \
  sudo install -o root -g root -m 0600 /path/to/private/token /etc/oci-arm-catcher/mcp-token
sudo systemd-run --wait --pipe \
  --property=User=oci-arm-catcher --property=Group=oci-arm-catcher \
  --property=LoadCredential=mcp-token:/etc/oci-arm-catcher/mcp-token \
  /usr/local/bin/oci-arm-catcher --env-file /etc/oci-arm-catcher/catcher.env check-notify
```

`check-notify` xác minh schema và đọc route `custom` qua `list_agents`. Sau khi lệnh thành công, đặt `NOTIFICATION_ENABLED=true` để timer xử lý hàng đợi. Khi dùng nguồn token khác với unit mặc định, chạy `sudo systemctl edit oci-arm-catcher-notify.service` và thêm `[Service]` cùng dòng trống giá trị `LoadCredential=` để gỡ khai báo mặc định. Đặt `MCP_TOKEN_FILE` trong `catcher.env` và cho user dịch vụ sở hữu file được trỏ đến với mode `0600`. Nếu đặt trực tiếp `MCP_TOKEN` trong `catcher.env`, toàn bộ file cần thuộc user dịch vụ và có mode `0600`. Sau khi áp dụng drop-in, chạy `sudo systemctl daemon-reload`. [OAuth metadata](https://github-discord-notify-bot.onrender.com/.well-known/oauth-protected-resource/mcp)

Worker lưu `jobId` dạng số và chỉ tăng con trỏ sau khi `get_notification_status` trả về `completed` cho đúng job. Nếu mất phản hồi enqueue, lần chạy timer sau dùng lại cùng endpoint, agent và idempotency key để lấy job đã có. Cơ chế này cần cơ sở dữ liệu idempotency của Discord Notify được giữ qua restart. Job `failed`, job không còn tra được, hoặc journal cũ có lần gửi đang dở đều cần người vận hành đối chiếu với server trước khi tiếp tục. Giữ nguyên journal khi kiểm tra, dùng key `oci-arm-catcher-<run_id>-<offset>` để tra giao dịch cũ. Journal cũ ở trạng thái chờ gửi tiếp tục từ offset đã lưu. [Discord Notify source](https://github.com/duyaivy/github-notifications-bot)

## 5. Start, stop và xem log

Sau khi dry-run đạt và bạn muốn bắt đầu cấp phát thật, bật service. Bật timer thông báo riêng sau khi kiểm tra MCP thành công.

```bash
sudo systemctl enable --now oci-arm-catcher.service
sudo systemctl enable --now oci-arm-catcher-notify.timer
# Khi đã bật BILLING_MONITOR_ENABLED=true và catcher billing đã xác minh được dữ liệu:
sudo systemctl enable --now oci-arm-catcher-billing.timer
sudo systemctl status oci-arm-catcher.service
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher.service -f
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher-notify.service
sudo systemctl stop oci-arm-catcher.service
sudo systemctl start oci-arm-catcher.service
sudo systemctl restart oci-arm-catcher.service
```

Systemd dùng namespace journal riêng với giới hạn 32 MB, file 8 MB và giữ tối đa 14 ngày. Timer cứ hai phút thử chuyển thông báo và đọc trạng thái delivery; lỗi MCP chỉ ảnh hưởng worker. Có thể gọi `sudo systemctl start oci-arm-catcher-notify.service` để đẩy hàng đợi. Restart dịch vụ hunt tiếp tục journal cũ và giữ thời điểm retry, thời lượng, bộ đếm và pending token. Deadline tính cả thời gian host tắt. Dùng một host, một user dịch vụ và một thư mục state duy nhất; filesystem cục bộ bền vững. Giữ hostname/clock đồng bộ. Khi đã hoàn tất, hết giới hạn, dừng do quota/tài khoản hoặc lỗi nghiêm trọng, journal vẫn là terminal qua reboot. Service đặt `Restart=no`.

## 6. VPS2 upgrade and rollback

Use the full SHA of the approved GitHub commit after CI has passed. The VPS2 checkout fetches directly from its existing GitHub `origin`.

### Inspect and build on VPS2

Run the following on VPS2, in Bash. Keep this shell open for the remaining commands.

```bash
set -euo pipefail
cd /home/vps2/oci-arm-catcher/oci-arm-catcher
git status --short
test -z "$(git status --porcelain)"
read -r -p 'Reviewed GitHub commit SHA: ' reviewed_commit
[[ "$reviewed_commit" =~ ^[0-9a-f]{40}$ ]]
git fetch origin main
git merge-base --is-ancestor "$reviewed_commit" FETCH_HEAD
git merge-base --is-ancestor HEAD "$reviewed_commit"
git show --stat --oneline "$reviewed_commit"
git switch --detach "$reviewed_commit"
git log -1 --oneline
if [[ ! -f Cargo.toml && -f oci-arm-catcher/Cargo.toml ]]; then cd oci-arm-catcher; fi
test -f Cargo.toml
test -f crates/cli/Cargo.toml

sudo /usr/local/bin/oci-arm-catcher --version
sudo -u oci-arm-catcher /opt/oci-cli/bin/oci --version
sudo stat -c '%a %U:%G %n' /usr/local/bin/oci-arm-catcher \
  /etc/oci-arm-catcher/catcher.env /etc/oci-arm-catcher/oci.config /var/lib/oci-arm-catcher
sudo systemctl show -p FragmentPath -p DropInPaths -p ActiveState \
  oci-arm-catcher.service oci-arm-catcher-notify.service oci-arm-catcher-notify.timer
sudo find /var/lib/oci-arm-catcher -maxdepth 3 -type f -printf '%m %u:%g %P\n'
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher.service -n 30 --no-pager

CARGO_PROFILE_RELEASE_LTO=false cargo build --release --locked --jobs 1 -p oci-arm-catcher
test -x target/release/oci-arm-catcher
target/release/oci-arm-catcher --version
```

Review the legacy journal for pending requests before upgrading. The read-only status command can also verify the stopped tree in the next step. In OCI Console, review Audit or the original request ID for the prior direct UpdateInstance. Confirm that the selected instance belongs to `CatcherTarget`, the shape change is settled, and the instance is `RUNNING`. A preview of the previous CPU and RAM alone cannot prove an update was rejected. Use an existing authorized Audit viewer or contact Oracle Support if the response is unclear.

### Stop, back up and install

```bash
sudo systemctl stop 'oci-arm-catcher-*.timer'
sudo systemctl stop oci-arm-catcher.service 'oci-arm-catcher-*.service'

backup="$(sudo mktemp -d /root/oci-arm-catcher-upgrade.XXXXXXXX)"
printf 'Private rollback backup is %s\n' "$backup"
sudo mkdir "$backup/units"
sudo cp -a /usr/local/bin/oci-arm-catcher "$backup/binary"
sudo cp -a /etc/oci-arm-catcher "$backup/config"
sudo cp -a /var/lib/oci-arm-catcher "$backup/state"
for unit in oci-arm-catcher.service oci-arm-catcher-notify.service \
  oci-arm-catcher-notify.timer oci-arm-catcher-resize.service oci-arm-catcher-resize@.service \
  oci-arm-catcher-hunt@.service oci-arm-catcher-billing.service oci-arm-catcher-billing.timer
do
  if sudo test -e "/etc/systemd/system/$unit"; then
    sudo cp -a "/etc/systemd/system/$unit" "$backup/units/$unit"
  fi
done

sudo install -o root -g root -m 0755 target/release/oci-arm-catcher \
  /usr/local/bin/oci-arm-catcher.new
sudo mv -T /usr/local/bin/oci-arm-catcher.new /usr/local/bin/oci-arm-catcher
sudo cmp -s target/release/oci-arm-catcher /usr/local/bin/oci-arm-catcher
sudo install -o root -g root -m 0644 deploy/oci-arm-catcher-{resize,resize@,hunt@,billing}.service \
  deploy/oci-arm-catcher-billing.timer /etc/systemd/system/
sudo systemd-analyze verify /etc/systemd/system/oci-arm-catcher-{resize,resize@,hunt@,billing}.service \
  /etc/systemd/system/oci-arm-catcher-billing.timer
sudo systemctl daemon-reload
sudo cmp -s "$backup/config/catcher.env" /etc/oci-arm-catcher/catcher.env
sudo cmp -s "$backup/config/oci.config" /etc/oci-arm-catcher/oci.config
for journal in hunt.json notify.json; do
  if sudo test -f "$backup/state/$journal"; then
    sudo cmp -s "$backup/state/$journal" "/var/lib/oci-arm-catcher/$journal"
  fi
done

catcher() {
  sudo -u oci-arm-catcher env -u OCI_ARM_CATCHER_ENDPOINT STATE_DIRECTORY=/var/lib/oci-arm-catcher \
    /usr/local/bin/oci-arm-catcher --env-file /etc/oci-arm-catcher/catcher.env \
      --oci-config /etc/oci-arm-catcher/oci.config "$@"
}
catcher status
catcher check
catcher list-instances
```

The upgrade reads the existing `hunt.json` and `notify.json` in place. The original run ID, request token, events and notification cursor remain available. New journals are created under `operations/`. If status shows `unresolved=true`, reconcile that operation before starting a new worker. Keep the OCI manual PAYG attestation and the exact SGD approvals in `catcher.env`. If verification fails or the attestation has expired, resolve it against the OCI Console before continuing.

### Select and verify the live resize target

Choose the OCID printed by `list-instances` and confirm it in OCI Console. Run the following in the same Bash shell. The `vps2-a1` profile keeps the target separate from the existing `catcher.env`. If the profile already exists, review it with `sudoedit /etc/oci-arm-catcher/resize.d/vps2-a1.env`.

```bash
read -r -p 'Verified instance OCID: ' resize_instance
[[ "$resize_instance" =~ ^ocid1\.instance\.[A-Za-z0-9._-]+$ ]]
sudo -u oci-arm-catcher /opt/oci-cli/bin/oci --config-file /etc/oci-arm-catcher/oci.config \
  --region ap-singapore-1 compute instance get --instance-id "$resize_instance" \
  --query 'data.{id:id,compartment:"compartment-id",ad:"availability-domain",shape:shape,state:"lifecycle-state",config:"shape-config"}'

sudo install -d -o root -g oci-arm-catcher -m 0750 /etc/oci-arm-catcher/resize.d
if ! sudo test -e /etc/oci-arm-catcher/resize.d/vps2-a1.env; then
  sudo install -o root -g oci-arm-catcher -m 0640 /dev/null /etc/oci-arm-catcher/resize.d/vps2-a1.env
  printf 'RESIZE_INSTANCE_ID=%s\nRESIZE_TARGET_OCPUS=2\nRESIZE_TARGET_MEMORY_GB=12\nRESIZE_RETRY_INTERVAL=285\nRESIZE_MAX_RUNTIME_SECONDS=2592000\nRESIZE_MAX_ATTEMPTS=9095\n' \
    "$resize_instance" | sudo tee /etc/oci-arm-catcher/resize.d/vps2-a1.env >/dev/null
fi

sudo systemd-run --wait --pipe --collect --unit=oci-arm-catcher-check-notify \
  -p User=oci-arm-catcher -p Group=oci-arm-catcher \
  -p LoadCredential=mcp-token:/etc/oci-arm-catcher/mcp-token \
  /usr/local/bin/oci-arm-catcher --env-file /etc/oci-arm-catcher/catcher.env check-notify
sudo systemctl enable --now oci-arm-catcher-billing.timer oci-arm-catcher-notify.timer
sudo systemctl list-timers 'oci-arm-catcher-*'
catcher billing
catcher resize --resize-profile vps2-a1 --dry-run
```

Read the preview before approving. It must show the verified instance OCID, its actual current state, a 2 OCPU and 12 GB target, the existing 100 GB boot volume, and a successful posted cost check. The resize service can cause an OCI reboot. Schedule the interruption before starting it.

If the original `resize` journal already exists, use its existing configuration and run `catcher resize --dry-run` to review it. Use `catcher status` to confirm which journal you are continuing.

### After operator approval only

```bash
sudo systemctl start oci-arm-catcher-resize@vps2-a1.service
sudo systemctl status oci-arm-catcher-resize@vps2-a1.service
sudo journalctl --namespace=oci-arm-catcher -u oci-arm-catcher-resize@vps2-a1.service -f
```

### Roll back the binary and packaged units

Use the private backup path printed above. Preserve the current journals and notification state. Restoring older journal copies after a cloud operation can lose intent or delivery state. Review the latest `status` output before rollback and keep all mutation services stopped until any pending request is reconciled and current billing and quotas are verified by a guarded binary.

```bash
: "${backup:?Set backup to the private directory printed during upgrade}"
catcher status
sudo systemctl stop oci-arm-catcher-billing.timer oci-arm-catcher-notify.timer
sudo systemctl stop oci-arm-catcher-resize.service oci-arm-catcher.service \
  oci-arm-catcher-billing.service oci-arm-catcher-notify.service \
  'oci-arm-catcher-hunt@*.service' 'oci-arm-catcher-resize@*.service'
sudo systemctl disable oci-arm-catcher-billing.timer
sudo mkdir -p "$backup/upgrade-units"
for unit in oci-arm-catcher-resize.service oci-arm-catcher-resize@.service oci-arm-catcher-hunt@.service \
  oci-arm-catcher-billing.service oci-arm-catcher-billing.timer
do
  sudo mv "/etc/systemd/system/$unit" "$backup/upgrade-units/$unit"
  if sudo test -e "$backup/units/$unit"; then
    sudo cp -a "$backup/units/$unit" "/etc/systemd/system/$unit"
  fi
done
sudo install -o root -g root -m 0755 "$backup/binary" /usr/local/bin/oci-arm-catcher.old
sudo mv -T /usr/local/bin/oci-arm-catcher.old /usr/local/bin/oci-arm-catcher
sudo systemctl daemon-reload
sudo /usr/local/bin/oci-arm-catcher --version
```

Keep OCI Cost Analysis and Budget alerts active during rollback. The legacy binary can deliver only the legacy outbox. Keep newer outboxes until a compatible notifier is restored.

## 7. Manage operations and recover

Use `catcher` as defined above. `prepare --operation-id NAME` saves a hunt. `resize --prepare --operation-id NAME` records the live starting shape and attached boot volume. Preparation starts the journal's runtime window. `run` or `resize` continues that operation with the same profile and configuration. Use a fresh operation ID and display name for a subsequent hunt.

```bash
catcher dry-run --operation-id second-hunt
catcher prepare --operation-id second-hunt
sudo systemctl start oci-arm-catcher-hunt@second-hunt.service
sudo systemctl stop oci-arm-catcher-hunt@second-hunt.service
sudo systemctl stop oci-arm-catcher-resize.service
catcher status --operation-id second-hunt
catcher archive --operation-id legacy
```

A stop ends the local worker. A request already sent to OCI can still finish. The state-directory lock serializes local workers. All mutation workers for the same tenancy on this host must share the state directory. OCI Console, separate hosts, the OCI CLI and other clients can change resources while the worker runs. Pause those changes during a guarded operation.

Put each named resize target in `resize.d/NAME.env` beside the shared env file. Each profile supplies `RESIZE_INSTANCE_ID`, `RESIZE_TARGET_OCPUS` and `RESIZE_TARGET_MEMORY_GB`. It can also set `COMPARTMENT_ID` and the three resize retry limits. The profile name is the journal ID by default. Use letters, digits, hyphens or underscores, up to 64 characters, and give each operation its own ID. The names `legacy` and `resize` are reserved. The existing `oci-arm-catcher-resize.service` continues to use the `RESIZE_*` settings in the shared file and journal ID `resize`. The template uses the shared credentials, billing policy, state directory and Discord delivery.

```bash
catcher resize --resize-profile vps2-a1 --dry-run
catcher status --resize-profile vps2-a1
```

For a different authorized account, choose its own OCI signing profile and a private env file with that account's compartment, subscription and billing policy. For example, use the following preflight.

```bash
sudo -u oci-arm-catcher env -u OCI_ARM_CATCHER_ENDPOINT STATE_DIRECTORY=/var/lib/oci-arm-catcher \
  /usr/local/bin/oci-arm-catcher --oci-config /etc/oci-arm-catcher/oci.config \
  --profile SECOND --env-file /etc/oci-arm-catcher/second.env dry-run --operation-id second-account-hunt
```

When sharing state, the notifier processes all queued notices using its configured Discord route. Only share it between accounts authorized to send to that route. The supplied systemd units use the existing default env file and signing profile. Use systemd drop-ins with the profile-specific command for additional background workers.

A confirmed capacity rejection can retry within the configured limits. If an OCI response was lost or ambiguous, retain the journal and request metadata. For resize, `catcher resume --operation-id resize` checks live OCI and completes the journal when it verifies the target CPU and RAM, unchanged boot volume and `RUNNING`. If OCI Audit or Support confirms the request was rejected and cannot still execute, `catcher resolve-rejected --operation-id resize` records that review after it verifies the original shape, ETag, boot volume and current guards. That closes the old operation. To try again, choose a new ID. If OCI cannot establish the outcome, leave the request pending. For an uncertain launch the worker can adopt the exact tagged instance. For a launch proven rejected by OCI Audit or Support, use `catcher resolve-rejected --operation-id legacy` (or the named hunt ID) to record the review. This verifies that no instance matches the pending request and retains its request metadata.

Use `catcher billing` to check costs immediately. After reviewing and resolving a confirmed charge, `catcher billing --review` rechecks OCI and can clear the persisted blocking incident. It never edits the baseline. After clearing the incident, use `catcher resume --operation-id NAME` to recheck the operation before restarting it. Keep reviewed baseline approvals exact. Review changes to hunt approvals separately when the existing journal pins a different baseline.

For a resize whose billing policy changed, compare `BILLING_MONITOR_ENABLED`, `BILLING_CURRENCY`, `BILLING_BASELINE` and the current subscription against Cost Analysis and the OCI Console. Reconcile any pending update first. Once the configuration has been reviewed and any account cost hold cleared, run `catcher resume --resize-profile vps2-a1 --review-billing-policy`. For the default journal, use `catcher resume --operation-id resize --review-billing-policy`. The command requires a fresh preflight and records the verified policy without issuing an update.

Cost Analysis can lag by up to 48 hours. The guard reads every Usage API page for 62 completed UTC days, checks the exact configured approvals inside that window, and requires a valid zero-cost or exactly approved row in the last three completed UTC days. Oracle's API documentation does not specify a row for every day or a completeness watermark. An empty recent period, including a response with only the two older SGD approvals, leaves PAYG resize blocked. Compare the UTC dates in the diagnostic with Cost Analysis using daily actual costs grouped by SKU, currency and resource ID. Check the full query range and recent dates again after the posting delay, and contact OCI Support if the API still provides only historical rows. Keep the two existing SGD approvals in place. Completion notices report the last verified sample time, and charges can appear after completion. [OCI Cost Analysis and Usage API](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm#Using_the_API)

The billing timer defaults to every six hours. Use `sudo systemctl edit oci-arm-catcher-billing.timer` to set another interval, for example:

```ini
[Timer]
OnCalendar=
OnCalendar=*-*-* 00/12:00:00 UTC
```

Then run `sudo systemctl daemon-reload` and `sudo systemctl restart oci-arm-catcher-billing.timer`. The notify timer uses the existing MCP configuration and retains the idempotency key and job ID until the server confirms delivery. After 48 hours without a verified posted observation, the billing worker queues an unavailable-data notice. It queues an additional notice when a previously clear account reports an unapproved charge.
