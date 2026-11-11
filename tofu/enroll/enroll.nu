def main [...names: string] {
  let url = ($env.FLEET_SERVER_URL? | default "")
  if ($url | is-empty) { error make { msg: "FLEET_SERVER_URL is not set" } }
  if ($env.FLEET_AGENT_TOKEN? | default "" | is-empty) { error make { msg: "FLEET_AGENT_TOKEN is not set" } }
  let fleet = ($env.FLEET_BIN? | default "fleet")
  let boxes = if ($names | is-empty) {
    ^tofu -chdir=tofu/boxes output -json box_names | from json
  } else {
    $names
  }
  let script = ($env.FILE_PWD | path join "box-enroll.sh")
  for box in $boxes {
    ^scp -q -o BatchMode=yes $script $"agent@($box):.box-enroll.sh"
    let result = (
      with-env { FLEET_CLIENT_TOKEN: $env.FLEET_AGENT_TOKEN } { ^$fleet box-token issue $box }
      | ^ssh -o BatchMode=yes $"agent@($box)" $"sudo sh ./.box-enroll.sh --name ($box) --server-url ($url)"
    )
    print $"($box): ($result | str trim)"
  }
}
