def main [...names: string] {
  let token = ($env.FLEET_BOX_TOKEN? | default "")
  let url = ($env.FLEET_SERVER_URL? | default "")
  if ($token | is-empty) { error make { msg: "FLEET_BOX_TOKEN is not set" } }
  if ($url | is-empty) { error make { msg: "FLEET_SERVER_URL is not set" } }
  let boxes = if ($names | is-empty) {
    ^tofu -chdir=tofu/boxes output -json box_names | from json
  } else {
    $names
  }
  let script = ($env.FILE_PWD | path join "box-enroll.sh")
  for box in $boxes {
    ^scp -q -o BatchMode=yes $script $"agent@($box):.box-enroll.sh"
    let result = ($token | ^ssh -o BatchMode=yes $"agent@($box)" $"sudo sh ./.box-enroll.sh --name ($box) --server-url ($url)")
    print $"($box): ($result | str trim)"
  }
}
